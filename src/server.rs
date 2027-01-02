// =============================================================================
// HYDRA-UMC-ORCHESTRATOR - src/server.rs
// Copyright (C) 2026 JuanenRac (Electro Hobby 3D) <electrohobby3d@gmail.com>
// GPL-3.0-or-later - see LICENSE
// =============================================================================
//! Plain JSON/HTTP surface (`tiny_http`, blocking, no async runtime) -
//! same convention as `HYDRA-UMC-TWIN`'s/`HYDRA-UMC-SWARM-SYNC`'s/
//! `HYDRA-UMC-HIL-BRIDGE`'s own `server.rs`.
//!
//! The `MissionRegistry` is real, shared, mutable state that must persist
//! across requests - `Arc<Mutex<..>>`, one lock acquired per request and
//! released before any call to Job-Dispatcher or before the response is
//! written, and durable across a real process restart (`mission.rs`'s own
//! `MissionRegistry::load()`/`persist()`, wired in by `main.rs`): every
//! handler below that mutates a mission calls `reg.persist()` before
//! responding, the same explicit convention `outbox.rs`'s callers use.
//!
//! Requests are served by a small pool of worker threads that share the
//! listener, so a slow client or a slow Job-Dispatcher call holds one
//! worker, not the whole API (`GET /health` keeps answering).
//!
//! The only stop this server sends is `POST /estop` (see `estop.rs`): a
//! latch that refuses new dispatches and starts, and a request to
//! HYDRA-UMC-SERVER to stop the robots. Everything else makes the mission
//! state machine reachable over a real API and grants no physical authority.

use std::collections::HashMap;
use std::io::Read;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::json;
use tiny_http::{Header, Method, Response, Server};

use crate::job_dispatcher;
use crate::mission::{
    is_valid_mission_id, CancelOutcome, FenceError, JobSpec, MissionRegistry, TransitionError,
};
use crate::outbox::RemoteCloseOutbox;

// how often the background pass below looks for a mission whose terminal
// outcome still has to be confirmed to Job-Dispatcher - see
// reconcile_pending_remote_closes()'s own doc comment. A close that keeps
// failing is retried less and less often (REMOTE_CLOSE_MAX_BACKOFF).
const REMOTE_CLOSE_RETRY_INTERVAL: Duration = Duration::from_secs(30);
const REMOTE_CLOSE_MAX_BACKOFF: Duration = Duration::from_secs(30 * 60);

/// How many threads serve requests at the same time.
const WORKER_THREADS: usize = 8;

type SharedRegistry = Arc<Mutex<MissionRegistry>>;
// shared the same way SharedRegistry is - both the request
// handlers below and the background reconciliation thread touch it.
// RemoteCloseOutbox already guards its own internal state with a Mutex
// (see outbox.rs), so only the Arc for cross-thread sharing is needed
// here, no extra outer lock.
type SharedOutbox = Arc<RemoteCloseOutbox>;

/// Real shared state every request handler sees: the in-memory mission
/// registry, HYDRA-UMC-JOB-DISPATCHER's own base URL (`None` if this
/// Orchestrator was started without `--job-dispatcher-url` - the
/// integration is a real, but optional, best-effort add-on, not a hard
/// dependency this server refuses to start without), and the real,
/// durable pending-remote-close outbox (see outbox.rs's own module doc).
pub struct AppState {
    pub registry: SharedRegistry,
    pub job_dispatcher_url: Option<String>,
    pub close_outbox: SharedOutbox,
    pub token: Option<String>,
    /// the signing key of HYDRA-UMC-SERVER when the operator turned its identity on (`--identity-key-file`): a signed token of the server is then accepted next to
    /// the token above, a viewer may read but not change, and nothing is open, not even `GET /health`
    pub identity_key: Option<Vec<u8>>,
    pub require_attempt: bool,
    /// `POST /replica/takeover` exists only when this is set
    pub takeover: bool,
    /// the healer leases (see `lease.rs`)
    pub leases: Mutex<crate::lease::LeaseTable>,
    /// when set, a recovery request must carry a lease it holds
    pub require_healer_lease: bool,
    /// the longest lease a caller may ask for
    pub lease_max_ttl_ms: u64,
    /// the global stop (see `estop.rs`); always present, the stop is never switched off
    pub estop: crate::estop::Estop,
    /// the receiving end of the events of Job-Dispatcher; `None` leaves the route unknown
    pub job_events: Option<crate::job_events::JobEventsConfig>,
    pub job_event_counters: crate::job_events::JobEventCounters,
    /// the events already taken, so that a delivery sent again changes nothing
    pub job_events_seen: Mutex<crate::job_events::SeenEvents>,
    /// whether the proofs of `POST /replica/takeover` are checked against the acknowledgements of the job-dispatcher
    pub verify_takeover: bool,
    /// whether `GET /metrics` is open (the `metrics` section of the configuration file)
    pub metrics: bool,
    /// watched node -> robot id (`node_robots` of the configuration file); a node that is not in it is its own robot
    pub node_robots: std::collections::BTreeMap<String, String>,
    /// the grasp step; `None` leaves the route unknown
    pub grasp: Option<crate::grasp::GraspConfig>,
    pub grasp_gate: crate::grasp::Gate,
    /// when set, a mission is completed without a verified grip
    pub complete_without_grasp: bool,
}

/// How the HTTP surface is protected. The default - no token, attempt
/// optional - is what a loopback-only deployment (the shipped systemd unit)
/// has always run with.
#[derive(Debug, Clone, Default)]
pub struct ServerOptions {
    /// when set, every route except `GET /health` needs
    /// `Authorization: Bearer <token>`
    pub token: Option<String>,
    /// the signing key of HYDRA-UMC-SERVER (see `server_identity.rs`); `None` (the default) leaves the earlier rules
    pub identity_key: Option<Vec<u8>>,
    /// when set, `start`/`complete`/`fail` must carry the `attempt` the
    /// mission was dispatched with, so a node that lost the mission (and was
    /// declared unavailable) cannot overwrite the one that holds it now
    pub require_attempt: bool,
    /// when above 0, only this many finished missions whose close Job-Dispatcher
    /// confirmed are kept in `missions.json`, the oldest are forgotten; 0 (the
    /// default) keeps every mission, as before
    pub keep_finished: usize,
    /// when set, `POST /replica/takeover` takes a replicated registry over (off by default: the route answers like an unknown one)
    pub takeover: bool,
    /// when set, the proofs a takeover brings are taken as given even with a job-dispatcher configured (`takeover.verify_with_dispatcher`
    /// false). Not set (the default): with a job-dispatcher, only a proof it also holds counts
    pub trust_takeover_proofs: bool,
    /// when set, `POST /nodes/{node}/recover` is only accepted from the holder of a healer lease (off by default: a recovery without a lease
    /// is still accepted while no healer lease is held)
    pub require_healer_lease: bool,
    /// the longest lease time a caller may ask for, in milliseconds (0 means the default of 60000)
    pub lease_max_ttl_ms: u64,
    /// when set, the mission registry is pushed to this swarm-sync node (see `swarm_push.rs`)
    pub swarm_push: Option<crate::swarm_push::PushConfig>,
    /// where the global stop is saved, audited and forwarded; `None` keeps it in memory with no forwarding
    pub estop: Option<crate::estop::EstopConfig>,
    /// the signed events of Job-Dispatcher are accepted at `POST /events/job-dispatcher` only with this (off by default)
    pub job_events: Option<crate::job_events::JobEventsConfig>,
    /// the health service over gRPC is served only with this (off by default)
    pub health_grpc: Option<crate::health_grpc::HealthGrpcConfig>,
    /// `GET /metrics` answers only with this (off by default: the route answers like an unknown one)
    pub metrics: bool,
    /// watched node -> robot id (`node_robots` of the configuration file); a node that is not in it is its own robot
    pub node_robots: std::collections::BTreeMap<String, String>,
    /// `POST /missions/{id}/grasp-verify` exists only with this (see `grasp.rs`; off by default)
    pub grasp: Option<crate::grasp::GraspConfig>,
    /// when set, a mission is completed without a verified grip (`grasp_verification.require_for_completion` false). Not set (the
    /// default): completing needs one, and with no `grasp` configured nothing can be completed
    pub complete_without_grasp: bool,
}

/// Request bodies here are a few dozen bytes; anything past this is refused
/// with 413 instead of being read into memory.
pub const MAX_BODY_BYTES: u64 = 64 * 1024;

/// True for the addresses that cannot be reached from another machine. Takes
/// a bare host (`127.0.0.1`, `::1`, `localhost`) or a host with a port
/// (`127.0.0.1:8114`, `[::1]:8114`, `localhost:8114`).
pub fn is_loopback_addr(addr: &str) -> bool {
    if let Ok(socket) = addr.parse::<std::net::SocketAddr>() {
        return socket.ip().is_loopback();
    }
    let host = match addr.rsplit_once(':') {
        Some((host, port)) if !host.contains(':') && port.chars().all(|c| c.is_ascii_digit()) => {
            host
        }
        _ => addr,
    };
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    host.trim_matches(|c| c == '[' || c == ']')
        .parse::<std::net::IpAddr>()
        .map(|ip| ip.is_loopback())
        .unwrap_or(false)
}

/// Why this process must not start: an API that dispatches, completes and
/// fails the missions of the fleet must not listen on the network without a
/// token unless the operator said so on purpose.
pub fn startup_problem(addr: &str, token: Option<&str>, allow_anonymous: bool) -> Option<String> {
    let has_token = token.is_some_and(|t| !t.is_empty());
    if is_loopback_addr(addr) || has_token || allow_anonymous {
        return None;
    }
    Some(format!(
        "refusing to listen on {addr} without a token: set --token (or ORCHESTRATOR_TOKEN), bind --addr 127.0.0.1, or pass --allow-anonymous to run an open API on purpose"
    ))
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn authorized(request: &tiny_http::Request, token: &Option<String>) -> bool {
    let Some(expected) = token else {
        return true;
    };
    request
        .headers()
        .iter()
        .find(|h| h.field.equiv("Authorization"))
        .and_then(|h| h.value.as_str().strip_prefix("Bearer "))
        .is_some_and(|given| constant_time_eq(given.as_bytes(), expected.as_bytes()))
}

fn identity_of(
    request: &tiny_http::Request,
    key: &[u8],
) -> Option<crate::server_identity::Identity> {
    let given = bearer(request)?;
    let now = crate::logging::now_ms() as f64 / 1000.0;
    crate::server_identity::verify_token(&given, key, now).ok()
}

/// The rule for every route: the earlier one (the token, when one is set) while the identity of HYDRA-UMC-SERVER is off; with its key, the token of the API or a
/// valid signed token of the SERVER (any role reads, `admin` or `operator` changes), and nothing else.
fn request_allowed(request: &tiny_http::Request, state: &AppState) -> bool {
    let Some(key) = state.identity_key.as_deref() else {
        return authorized(request, &state.token);
    };
    if state.token.is_some() && authorized(request, &state.token) {
        return true;
    }
    match identity_of(request, key) {
        Some(identity) => {
            crate::server_identity::is_read_method(request.method().as_str())
                || identity.can_write()
        }
        None => false,
    }
}

fn json_header() -> Header {
    Header::from_bytes(&b"Content-Type"[..], &b"application/json"[..]).unwrap()
}

/// The numbers of this service for `GET /metrics` (see `service_metrics.rs`).
static METRICS: crate::service_metrics::ServiceMetrics =
    crate::service_metrics::ServiceMetrics::new("hydra-umc-orchestrator");

fn write_json(request: tiny_http::Request, status: u16, body: &serde_json::Value) {
    METRICS.count(status);
    let text = body.to_string();
    let response = Response::from_string(text)
        .with_status_code(status)
        .with_header(json_header());
    let _ = request.respond(response);
}

struct BodyError {
    status: u16,
    message: String,
}

fn read_body(request: &mut tiny_http::Request) -> Result<String, BodyError> {
    // a body that announces more than the limit is refused before a single
    // byte is read, so a client cannot park a worker on a huge, slow upload
    if request
        .body_length()
        .is_some_and(|len| len as u64 > MAX_BODY_BYTES)
    {
        return Err(BodyError {
            status: 413,
            message: format!("request body is larger than {MAX_BODY_BYTES} bytes"),
        });
    }
    let mut raw = String::new();
    match Read::take(request.as_reader(), MAX_BODY_BYTES + 1).read_to_string(&mut raw) {
        Ok(_) if raw.len() as u64 > MAX_BODY_BYTES => Err(BodyError {
            status: 413,
            message: format!("request body is larger than {MAX_BODY_BYTES} bytes"),
        }),
        Ok(_) => Ok(raw),
        Err(e) => Err(BodyError {
            status: 400,
            message: e.to_string(),
        }),
    }
}

/// Reads the body, or answers 400/413 and is done with the request.
macro_rules! body_or_reply {
    ($request:ident) => {
        match read_body(&mut $request) {
            Ok(raw) => raw,
            Err(e) => {
                write_json($request, e.status, &json!({"error": e.message}));
                return;
            }
        }
    };
}

/// Decodes `%XX` escapes in one path segment (`a%20b` -> `a b`). A malformed
/// escape is kept as it is.
fn percent_decode(segment: &str) -> String {
    let bytes = segment.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).ok();
            if let Some(value) = hex.and_then(|h| u8::from_str_radix(h, 16).ok()) {
                out.push(value);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Splits `/missions/m1/dispatch` into `["missions", "m1", "dispatch"]`,
/// dropping empty segments (a leading `/` would otherwise produce a
/// leading empty string) and decoding `%XX` escapes, so a node name with a
/// space or a slash in it still names the node it was meant to.
fn segments(path: &str) -> Vec<String> {
    path.split('/')
        .filter(|s| !s.is_empty())
        .map(percent_decode)
        .collect()
}

pub fn bind(addr: &str) -> std::io::Result<Server> {
    Server::http(addr).map_err(std::io::Error::other)
}

pub fn run(
    server: Server,
    job_dispatcher_url: Option<String>,
    close_outbox: RemoteCloseOutbox,
    registry: MissionRegistry,
    options: ServerOptions,
) {
    METRICS.start();
    let keep_finished = options.keep_finished;
    let state = Arc::new(AppState {
        registry: Arc::new(Mutex::new(registry)),
        job_dispatcher_url,
        close_outbox: Arc::new(close_outbox),
        metrics: options.metrics,
        node_robots: options.node_robots.clone(),
        token: options.token.filter(|t| !t.is_empty()),
        identity_key: options.identity_key,
        require_attempt: options.require_attempt,
        takeover: options.takeover,
        leases: Mutex::new(crate::lease::LeaseTable::new()),
        require_healer_lease: options.require_healer_lease,
        lease_max_ttl_ms: if options.lease_max_ttl_ms == 0 {
            60_000
        } else {
            options.lease_max_ttl_ms
        },
        estop: crate::estop::Estop::new(options.estop.clone().unwrap_or_default()),
        job_events: options.job_events.clone(),
        job_event_counters: crate::job_events::JobEventCounters::default(),
        job_events_seen: Mutex::new(crate::job_events::SeenEvents::default()),
        verify_takeover: !options.trust_takeover_proofs,
        grasp: options.grasp,
        grasp_gate: Default::default(),
        complete_without_grasp: options.complete_without_grasp,
    });

    // kept alive until `serve` below returns: dropping the handle would stop the service
    let _health_grpc = if let Some(config) = options.health_grpc.clone() {
        let shared = Arc::clone(&state);
        let source: crate::health_grpc::ReportSource =
            Arc::new(move || crate::health_grpc::report(&shared.registry, shared.estop.engaged()));
        match crate::health_grpc::spawn(config, source) {
            Ok(handle) => Some(handle),
            Err(e) => {
                crate::log_line!("fatal: {e}");
                std::process::exit(1);
            }
        }
    } else {
        None
    };

    if let Some(config) = options.swarm_push.clone() {
        crate::swarm_push::spawn(Arc::clone(&state.registry), config);
    }

    // a global stop the server has not confirmed (it was down, or the process restarted) is asked again until it does
    if state.estop.retries_server() || state.estop.retries_hold() {
        let shared = Arc::clone(&state);
        thread::spawn(move || shared.estop.run_retries());
    }

    if keep_finished > 0 {
        let registry = Arc::clone(&state.registry);
        thread::spawn(move || loop {
            let removed = registry.lock().unwrap().compact_finished(keep_finished);
            if removed > 0 {
                crate::log_line!(
                    "forgot {removed} finished mission(s) beyond the {keep_finished} that are kept"
                );
            }
            thread::sleep(REMOTE_CLOSE_RETRY_INTERVAL);
        });
    }

    // only spawned when Job-Dispatcher integration is actually
    // configured at all (matching every other real call site in this
    // file) - see reconcile_pending_remote_closes()'s own doc comment.
    if let Some(base_url) = state.job_dispatcher_url.clone() {
        let registry = Arc::clone(&state.registry);
        let outbox = Arc::clone(&state.close_outbox);
        // A terminal mission whose close was never confirmed (the process
        // died between recording the outcome and the outbox entry) is
        // picked up from the registry itself.
        adopt_unconfirmed_closes(&registry, &outbox);
        thread::spawn(move || {
            // A real attempt right now, before waiting a full interval: the
            // whole point of persisting the outbox is a restart recovering
            // fast, not just eventually.
            let mut schedule = RetrySchedule::default();
            loop {
                settle_unknown_missions(&registry, &base_url);
                reconcile_due(&registry, &outbox, &base_url, &mut schedule, Instant::now());
                thread::sleep(REMOTE_CLOSE_RETRY_INTERVAL);
            }
        });
    }

    let address = Arc::new(server.server_addr());
    let (queue, waiting) = std::sync::mpsc::channel::<tiny_http::Request>();
    let waiting = Arc::new(Mutex::new(waiting));
    for _ in 0..WORKER_THREADS {
        let waiting = Arc::clone(&waiting);
        let address = Arc::clone(&address);
        let state = Arc::clone(&state);
        thread::spawn(move || loop {
            let next = waiting.lock().unwrap().recv();
            let Ok(request) = next else { break };
            answer(request, &address, &state);
        });
    }
    // The stop and the health check never queue behind the other routes: each one has a thread of its own, so clients that are slow
    // to send, or calls that wait for Job-Dispatcher, cannot hold them up.
    for request in server.incoming_requests() {
        if goes_first(request.method(), request.url()) {
            let address = Arc::clone(&address);
            let state = Arc::clone(&state);
            thread::spawn(move || answer(request, &address, &state));
        } else if queue.send(request).is_err() {
            break;
        }
    }
}

fn goes_first(method: &Method, url: &str) -> bool {
    let decoded = segments(url.split('?').next().unwrap_or(""));
    let parts: Vec<&str> = decoded.iter().map(String::as_str).collect();
    matches!(
        (method, parts.as_slice()),
        (Method::Get, ["health"])
            | (Method::Get, ["estop"])
            | (Method::Post, ["estop"])
            | (Method::Post, ["estop", "release"])
    )
}

/// Answers one request.
fn answer(request: tiny_http::Request, address: &tiny_http::ListenAddr, state: &AppState) {
    let credential = state.token.is_some() || state.identity_key.is_some();
    let Some(mut request) = crate::host_guard::screen(request, address, credential) else {
        return;
    };
    let url = request.url().to_string();
    let path = url.split('?').next().unwrap_or("").to_string();
    let method = request.method().clone();
    let decoded = segments(&path);
    let parts: Vec<&str> = decoded.iter().map(String::as_str).collect();

    // The global stop and the signed events of Job-Dispatcher have their own checks (a stop is never held up by the
    // general ones), so they are answered before the common token check.
    match (&method, parts.as_slice()) {
        (Method::Get, ["estop"])
        | (Method::Post, ["estop"])
        | (Method::Post, ["estop", "release"]) => {
            handle_estop(request, state, &method, &parts);
            return;
        }
        (Method::Post, ["events", "job-dispatcher"]) => {
            if state.job_events.is_none() {
                write_json(request, 404, &json!({"error": "not found"}));
                return;
            }
            let raw = body_or_reply!(request);
            handle_job_event(request, state, &raw);
            return;
        }
        _ => {}
    }

    // the numbers of the service: the token when one is set, 401 without it (numbers only, never a mission, a node or a token)
    if crate::service_metrics::is_metrics_request(&request) {
        if !state.metrics {
            write_json(request, 404, &json!({"error": "not found"}));
            return;
        }
        // with a token the caller presents it; without one only a caller on this machine may read the numbers
        let allowed = if state.identity_key.is_some() {
            request_allowed(&request, state)
        } else if state.token.is_some() {
            authorized(&request, &state.token)
        } else {
            request.remote_addr().is_some_and(|a| a.ip().is_loopback())
        };
        let checks = [("registry", !state.registry.is_poisoned())];
        METRICS.respond(request, env!("CARGO_PKG_VERSION"), allowed, &checks);
        return;
    }

    // liveness stays open so a watchdog can probe it without a credential
    let is_health = matches!((&method, parts.as_slice()), (Method::Get, ["health"]));
    if (!is_health || state.identity_key.is_some()) && !request_allowed(&request, state) {
        write_json(
            request,
            401,
            &json!({"error": "missing or wrong bearer token"}),
        );
        return;
    }

    match (method.clone(), parts.as_slice()) {
        (Method::Get, ["health"]) => {
            let failing = failing_check(state);
            write_json(
                request,
                // a registry that cannot be written still dispatches: 503 would make a standby take over and dispatch too
                if failing == Some("registry") {
                    503
                } else {
                    200
                },
                &json!({
                    "status": if failing.is_some() { "degraded" } else { "ok" },
                    "failing": failing,
                    "name": "HYDRA-UMC-ORCHESTRATOR",
                    "version": env!("CARGO_PKG_VERSION"),
                }),
            )
        }
        (Method::Get, ["missions"]) => handle_list(request, state, &url),
        (Method::Get, ["missions", id]) => handle_get(request, state, id),
        (Method::Post, ["missions"]) => {
            let raw = body_or_reply!(request);
            handle_add(request, state, &raw);
        }
        (Method::Post, ["missions", id, "dispatch"]) => {
            let raw = body_or_reply!(request);
            handle_dispatch(request, state, id, &raw);
        }
        (Method::Post, ["missions", id, "auto-dispatch"]) => {
            handle_auto_dispatch(request, state, id)
        }
        (Method::Post, ["missions", id, "start"]) => {
            let raw = body_or_reply!(request);
            handle_start(request, state, id, &raw);
        }
        (Method::Post, ["missions", id, "complete"]) => {
            let raw = body_or_reply!(request);
            handle_complete(request, state, id, &raw);
        }
        (Method::Post, ["missions", id, "cancel"]) => handle_cancel(request, state, id),
        (Method::Post, ["missions", id, "fail"]) => {
            let raw = body_or_reply!(request);
            handle_fail(request, state, id, &raw);
        }
        (Method::Post, ["missions", id, "grasp-verify"]) if state.grasp.is_some() => {
            let raw = body_or_reply!(request);
            handle_grasp_verify(request, state, id, &raw);
        }
        (Method::Get, ["replica"]) => handle_replica(request, state, &url),
        (Method::Post, ["replica", "takeover"]) => {
            if !state.takeover {
                write_json(request, 404, &json!({"error": "not found"}));
                return;
            }
            let raw = body_or_reply!(request);
            handle_takeover(request, state, &raw);
        }
        (Method::Get, ["plans"]) => handle_plan_list(request, state),
        (Method::Get, ["plans", id]) => handle_plan_get(request, state, id),
        (Method::Post, ["plans"]) => {
            let raw = body_or_reply!(request);
            handle_plan_add(request, state, &raw);
        }
        (Method::Get, ["leases"]) => handle_lease_list(request, state),
        (Method::Post, ["leases", name, action])
            if matches!(*action, "acquire" | "renew" | "release") =>
        {
            let raw = body_or_reply!(request);
            handle_lease(request, state, name, action, &raw);
        }
        (Method::Post, ["nodes", node, "recover"]) => {
            let claim = lease_claim(&request);
            handle_recover(request, state, node, claim)
        }
        (Method::Get, ["nodes", node, "jobs"]) => handle_node_jobs(request, state, node),
        (Method::Get, ["stats"]) => handle_stats(request, state),
        _ => write_json(request, 404, &json!({"error": "not found"})),
    }
}

/// Who is asking for the global stop: the general token makes an operator, the administrator token (when one is configured) an
/// administrator. With a single token, or none (a loopback lab), the requester is an administrator: there is only one role.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
enum Role {
    /// a viewer of the identity of HYDRA-UMC-SERVER: it may read the state of the stop, not change it
    Viewer,
    Operator,
    Admin,
}

fn bearer(request: &tiny_http::Request) -> Option<String> {
    request
        .headers()
        .iter()
        .find(|h| h.field.equiv("Authorization"))
        .and_then(|h| h.value.as_str().strip_prefix("Bearer "))
        .map(str::to_string)
}

fn estop_role(request: &tiny_http::Request, state: &AppState) -> Option<Role> {
    let admin = state.estop.admin_token().filter(|t| !t.is_empty());
    if let Some(key) = state.identity_key.as_deref() {
        // with the identity of HYDRA-UMC-SERVER on there is no open lab: a signed token of the server decides the role
        if let Some(identity) = identity_of(request, key) {
            return Some(match identity.role.as_str() {
                "admin" => Role::Admin,
                "operator" => Role::Operator,
                _ => Role::Viewer,
            });
        }
    } else if state.token.is_none() && admin.is_none() {
        return Some(Role::Admin);
    }
    let given = bearer(request).unwrap_or_default();
    if admin.is_some_and(|a| crate::hmac::constant_time_eq(given.as_bytes(), a.as_bytes())) {
        return Some(Role::Admin);
    }
    if state
        .token
        .as_deref()
        .is_some_and(|t| crate::hmac::constant_time_eq(given.as_bytes(), t.as_bytes()))
    {
        return Some(if admin.is_some() {
            Role::Operator
        } else {
            Role::Admin
        });
    }
    // With only an administrator token the mission routes are open, so stopping is open too; releasing is not.
    if state.identity_key.is_none() && state.token.is_none() && given.is_empty() {
        return Some(Role::Operator);
    }
    None
}

#[derive(Deserialize, Default)]
struct EstopRequest {
    #[serde(default)]
    by: String,
    #[serde(default)]
    reason: String,
}

/// The ids of the missions that were moving when the stop came. Only looked at with `try_lock`: a busy registry never delays a stop.
fn moving_missions(state: &AppState) -> Option<Vec<String>> {
    let reg = state.registry.try_lock().ok()?;
    Some(
        reg.all()
            .filter(|m| matches!(m.state_label(), "Dispatched" | "InProgress"))
            .map(|m| m.id.clone())
            .collect(),
    )
}

/// What keeps this service from doing its work, if anything.
fn failing_check(state: &AppState) -> Option<&'static str> {
    if state.registry.is_poisoned() {
        return Some("registry");
    }
    // never waits: health is answered while another request holds the registry
    if state
        .registry
        .try_lock()
        .is_ok_and(|reg| reg.persist_failed())
    {
        return Some("registry_storage");
    }
    None
}

/// GET /estop (state), POST /estop (engage; an operator or an administrator, no confirmation) and POST /estop/release (administrator only).
/// A bad or missing body never prevents a stop.
fn handle_estop(request: tiny_http::Request, state: &AppState, method: &Method, parts: &[&str]) {
    let mut request = request;
    let Some(role) = estop_role(&request, state) else {
        write_json(
            request,
            401,
            &json!({"error": "missing or wrong bearer token"}),
        );
        return;
    };
    if *method == Method::Get {
        write_json(request, 200, &state.estop.status());
        return;
    }
    if role == Role::Viewer {
        write_json(
            request,
            403,
            &json!({"error": "a viewer may read the state of the global stop but not change it", "engaged": state.estop.engaged()}),
        );
        return;
    }
    // The body only says who and why. It is read when it is small (it has then arrived with the request) and never waited for:
    // the latch comes first.
    let arrived = request.body_length().is_some_and(|len| len <= 1024)
        && header_text(&request, "Expect").is_none();
    let raw = if arrived {
        read_body(&mut request).unwrap_or_default()
    } else {
        String::new()
    };
    let body: EstopRequest = serde_json::from_str(&raw).unwrap_or_default();
    if parts.len() == 2 {
        if role != Role::Admin {
            state.estop.audit_refused_release(&body.by);
            write_json(
                request,
                403,
                &json!({"error": "only an administrator may release the global stop", "engaged": state.estop.engaged()}),
            );
            return;
        }
        let out = state.estop.release(&body.by);
        write_json(request, 200, &out);
        return;
    }
    let affected = moving_missions(state);
    let out = state.estop.trigger(&body.by, &body.reason, affected);
    write_json(request, 200, &out);
}

fn now_seconds() -> u64 {
    crate::logging::now_ms() / 1000
}

/// POST /events/job-dispatcher: one signed event. Only `assigned` changes a mission (Pending -> Dispatched).
fn handle_job_event(request: tiny_http::Request, state: &AppState, raw: &str) {
    let Some(config) = &state.job_events else {
        write_json(request, 404, &json!({"error": "not found"}));
        return;
    };
    let timestamp = header_text(&request, "X-Hydra-Timestamp");
    let signature = header_text(&request, "X-Hydra-Signature");
    let event = match crate::job_events::verify(
        config,
        timestamp.as_deref(),
        signature.as_deref(),
        raw,
        now_seconds(),
    ) {
        Ok(event) => event,
        Err(refusal) => {
            state
                .job_event_counters
                .refused
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            write_json(
                request,
                refusal.status(),
                &json!({"error": refusal.to_string()}),
            );
            return;
        }
    };
    state.job_event_counters.count(&event.kind);
    crate::log_line!(
        "job-dispatcher event {} ({}) for job {} on attempt {}",
        event.id,
        event.kind,
        event.job_id,
        event.attempt
    );
    if event.kind != "assigned" {
        write_json(
            request,
            200,
            &json!({"applied": false, "reason": "only an assignment changes a mission"}),
        );
        return;
    }
    // The stop is looked at before the event is noted as seen: sent again after the release, it is still new.
    if state.estop.engaged() {
        write_json(
            request,
            200,
            &json!({"applied": false, "reason": "the global stop is engaged"}),
        );
        return;
    }
    if !state
        .job_events_seen
        .lock()
        .unwrap()
        .take(event.id, event.attempt)
    {
        write_json(
            request,
            200,
            &json!({"applied": false, "reason": "this event was already taken"}),
        );
        return;
    }
    let applied = {
        let mut reg = state.registry.lock().unwrap();
        let outcome = match reg.get_mut(&event.job_id) {
            None => Err("not one of this orchestrator's missions"),
            // an assignment of an attempt the mission has already left behind (0 = not stated)
            Some(m) if event.attempt != 0 && event.attempt < m.attempt => {
                Err("the event is for an earlier attempt of this mission")
            }
            Some(m) => m
                .dispatch(event.robot_id.clone())
                .map_err(|_| "the mission is not pending"),
        };
        if outcome.is_ok() {
            reg.persist();
        }
        outcome
    };
    match applied {
        Ok(()) => write_json(request, 200, &json!({"applied": true})),
        Err(reason) => write_json(request, 200, &json!({"applied": false, "reason": reason})),
    }
}

/// Counts per state, how many closes still wait for Job-Dispatcher, and
/// where Job-Dispatcher is.
fn handle_stats(request: tiny_http::Request, state: &AppState) {
    let (count, mut by_state) = {
        let reg = state.registry.lock().unwrap();
        let mut by_state: std::collections::BTreeMap<&'static str, usize> =
            std::collections::BTreeMap::new();
        for mission in reg.all() {
            *by_state.entry(mission.state_label()).or_default() += 1;
        }
        (reg.all().count(), by_state)
    };
    by_state.entry("Pending").or_default();
    let now = crate::logging::now_ms();
    let oldest_close_age_seconds = state
        .close_outbox
        .oldest_pending_since_ms()
        .map(|since| now.saturating_sub(since) / 1000);
    let health = job_dispatcher::health();
    write_json(
        request,
        200,
        &json!({
            "missionCount": count,
            "missionsByState": by_state,
            "pendingRemoteCloses": state.close_outbox.pending().len(),
            "oldestPendingCloseAgeSeconds": oldest_close_age_seconds,
            "jobDispatcherUrl": state.job_dispatcher_url,
            "estop": state.estop.status(),
            "jobEvents": {
                "enabled": state.job_events.is_some(),
                "received": state.job_event_counters.snapshot(),
            },
            "jobDispatcher": {
                "lastOkAtMs": health.last_ok_ms,
                "lastError": health.last_error,
                "lastErrorAtMs": health.last_error_ms,
            },
        }),
    );
}

/// The optional fencing fields of a start/complete/fail request.
#[derive(Deserialize, Default)]
struct FenceFields {
    #[serde(default)]
    attempt: Option<u32>,
    #[serde(default)]
    node: Option<String>,
}

fn parse_fence(raw: &str) -> Result<FenceFields, String> {
    if raw.trim().is_empty() {
        return Ok(FenceFields::default());
    }
    serde_json::from_str(raw).map_err(|e| format!("malformed request JSON: {e}"))
}

fn fence_status(error: &FenceError) -> u16 {
    match error {
        FenceError::AttemptRequired => 400,
        FenceError::StaleAttempt { .. } | FenceError::WrongNode { .. } => 409,
    }
}

#[derive(Debug, Deserialize)]
struct AddRequest {
    id: String,
    #[serde(default)]
    priority: i32,
    #[serde(default, rename = "requiredTool")]
    required_tool: String,
    #[serde(default)]
    location: String,
    #[serde(default, rename = "dependsOn")]
    depends_on: Vec<String>,
}

/// Reads the body of `POST /missions` as a mission, or - when it carries an `operation_id` - as the common Operation of the SDK
/// (`operation.schema.json`), which is what the semantic planner hands over: the id of the operation is the id of the mission and
/// the `priority`, `required_tool`, `location` and `depends_on` of its `params` are the ones of the job. The operation has to be in
/// the contract's first state (`received`), and a repeated POST of the same operation is the same mission.
fn parse_add_request(raw: &str) -> Result<AddRequest, String> {
    let value: serde_json::Value =
        serde_json::from_str(raw).map_err(|e| format!("malformed request JSON: {e}"))?;
    if value.get("operation_id").is_none() {
        return serde_json::from_value(value).map_err(|e| format!("malformed request JSON: {e}"));
    }
    if value.get("schema_version").and_then(|v| v.as_str()) != Some("1.0") {
        return Err("operation: schema_version must be \"1.0\"".to_string());
    }
    if value.get("status").and_then(|v| v.as_str()) != Some("received") {
        return Err(
            "operation: only an operation in the state \"received\" can become a mission"
                .to_string(),
        );
    }
    let id = value
        .get("operation_id")
        .and_then(|v| v.as_str())
        .ok_or("operation: operation_id must be a string")?
        .to_string();
    let params = value
        .get("params")
        .and_then(|v| v.as_object())
        .ok_or("operation: params must be an object")?;
    let text = |key: &str| -> Result<String, String> {
        match params.get(key) {
            None => Ok(String::new()),
            Some(v) => v
                .as_str()
                .map(str::to_string)
                .ok_or_else(|| format!("operation: params.{key} must be a string")),
        }
    };
    crate::approval::check_here(&id, params)?;
    let priority = match params.get("priority") {
        None => 0,
        Some(v) => v
            .as_i64()
            .and_then(|n| i32::try_from(n).ok())
            .ok_or("operation: params.priority must be an integer")?,
    };
    let depends_on = match params.get("depends_on") {
        None => Vec::new(),
        Some(v) => v
            .as_array()
            .and_then(|items| {
                items
                    .iter()
                    .map(|item| item.as_str().map(str::to_string))
                    .collect::<Option<Vec<_>>>()
            })
            .ok_or("operation: params.depends_on must be a list of strings")?,
    };
    Ok(AddRequest {
        id,
        priority,
        required_tool: text("required_tool")?,
        location: text("location")?,
        depends_on,
    })
}

fn handle_add(request: tiny_http::Request, state: &AppState, raw: &str) {
    let req: AddRequest = match parse_add_request(raw) {
        Ok(r) => r,
        Err(e) => {
            write_json(request, 400, &json!({"error": e}));
            return;
        }
    };
    if !is_valid_mission_id(&req.id) {
        write_json(
            request,
            400,
            &json!({"error": "mission id must be 1 to 128 characters of A-Z a-z 0-9 . _ -"}),
        );
        return;
    }
    let spec = JobSpec {
        priority: req.priority,
        required_tool: req.required_tool,
        location: req.location,
        depends_on: req.depends_on,
    };

    let (mission_snapshot, spec, persisted) = {
        let mut reg = state.registry.lock().unwrap();
        // A repeated POST of a mission that already ended must not be sent
        // to Job-Dispatcher again: a resubmission of a failed job there
        // resets it to pending, and it would run work this orchestrator
        // already closed.
        if let Some(existing) = reg.get(&req.id) {
            if existing.is_terminal() {
                let body = json!({
                    "error": format!("mission {:?} already exists and is finished", req.id),
                    "mission": existing,
                });
                drop(reg);
                write_json(request, 409, &body);
                return;
            }
        }
        let mission = reg.add_with_spec(req.id, spec);
        let snapshot = serde_json::to_value(&*mission).unwrap();
        let spec = mission.spec.clone();
        reg.persist();
        (snapshot, spec, !reg.persist_failed())
    };
    // Real, deliberate second half of the "full chain": every mission
    // this Orchestrator now knows about is also submitted as a real job
    // to Job-Dispatcher's own queue, so its real tool-aware/fairness
    // routing has something to route - best-effort (a Job-Dispatcher
    // that's down doesn't stop a mission from existing here, this
    // registry is the source of truth for mission STATE regardless). The
    // submission is idempotent, so posting the mission again retries it.
    let job_submission = submit_to_job_dispatcher_if_configured(
        state,
        mission_snapshot["id"].as_str().unwrap_or_default(),
        &spec,
    );

    write_json(
        request,
        200,
        &json!({"mission": mission_snapshot, "jobDispatcher": job_submission, "persisted": persisted}),
    );
}

/// `POST /plans`: a graph of stages becomes one mission per stage (`<plan>.<stage>`, with the `dependsOn` of the graph). Posting the same
/// plan again is the same plan: the stages that exist are kept as they are and the submission to the job-dispatcher is repeated.
fn handle_plan_add(request: tiny_http::Request, state: &AppState, raw: &str) {
    let plan_request: crate::plan::PlanRequest = match serde_json::from_str(raw) {
        Ok(r) => r,
        Err(e) => {
            write_json(
                request,
                400,
                &json!({"error": format!("malformed request JSON: {e}")}),
            );
            return;
        }
    };
    let order = match crate::plan::validate(&plan_request) {
        Ok(order) => order,
        Err(e) => {
            write_json(request, 400, &json!({"error": e}));
            return;
        }
    };
    let mut specs: Vec<(String, JobSpec)> = Vec::new();
    {
        let mut reg = state.registry.lock().unwrap();
        // a stage id that is already a mission of something else must not be taken over
        for stage in &plan_request.stages {
            let id = crate::plan::stage_mission_id(&plan_request.id, &stage.id);
            if let Some(existing) = reg.get(&id) {
                if existing.plan.as_deref() != Some(plan_request.id.as_str()) {
                    drop(reg);
                    write_json(
                        request,
                        409,
                        &json!({"error": format!("mission {id:?} already exists and is not a stage of this plan")}),
                    );
                    return;
                }
            }
        }
        for &i in &order {
            let stage = &plan_request.stages[i];
            let spec = JobSpec {
                priority: stage.priority,
                required_tool: stage.required_tool.clone(),
                location: stage.location.clone(),
                depends_on: stage
                    .depends_on
                    .iter()
                    .map(|d| crate::plan::stage_mission_id(&plan_request.id, d))
                    .collect(),
            };
            let id = crate::plan::stage_mission_id(&plan_request.id, &stage.id);
            let mission = reg.add_stage(id.clone(), spec, &plan_request.id);
            // a finished stage is not sent again: the dispatcher would put a failed or cancelled job back in its queue
            if !mission.is_terminal() {
                specs.push((id, mission.spec.clone()));
            }
        }
        reg.persist();
    }
    // Stages are submitted in an order in which every job comes after the jobs it waits for.
    let submissions: Vec<serde_json::Value> = specs
        .iter()
        .map(|(id, spec)| {
            let mut result = submit_to_job_dispatcher_if_configured(state, id, spec);
            result["mission"] = json!(id);
            result
        })
        .collect();
    let view = plan_view(state, &plan_request.id);
    write_json(
        request,
        200,
        &json!({"plan": view, "jobDispatcher": submissions}),
    );
}

/// `GET /replica`: every mission as the record HYDRA-UMC-SWARM-SYNC replicates under `mission/<id>` (see `replica.rs`). `?owner=NAME`
/// names this orchestrator as the owner of the missions no robot holds (default `orchestrator`).
fn handle_replica(request: tiny_http::Request, state: &AppState, url: &str) {
    let owner = url
        .split_once('?')
        .map(|(_, q)| q)
        .unwrap_or("")
        .split('&')
        .find_map(|pair| pair.strip_prefix("owner="))
        .map(percent_decode)
        .unwrap_or_else(|| "orchestrator".to_string());
    if owner.trim().is_empty() || owner.len() > 64 || owner.chars().any(char::is_control) {
        write_json(
            request,
            400,
            &json!({"error": "owner must be 1 to 64 printable characters"}),
        );
        return;
    }
    let reg = state.registry.lock().unwrap();
    let records = crate::replica::records(&reg, &owner);
    write_json(request, 200, &json!({"records": records}));
}

/// The most records or proofs one takeover may carry.
const TAKEOVER_MAX_ITEMS: usize = 5000;

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct TakeoverRequest {
    records: Vec<crate::replica::ReplicaRecord>,
    #[serde(default)]
    confirmed_stopped: Vec<crate::replica::StopEvidence>,
}

/// `POST /replica/takeover` (only with `--takeover`): takes the records of another orchestrator into this registry. A mission that was in
/// flight goes back to `Pending` with its attempt raised only if `confirmed_stopped` proves its holder stopped it (holder, mission and
/// attempt must all match); otherwise it stays `Unknown`. A mission already held here is never overwritten.
fn handle_takeover(request: tiny_http::Request, state: &AppState, raw: &str) {
    let req: TakeoverRequest = match serde_json::from_str(raw) {
        Ok(r) => r,
        Err(e) => {
            write_json(
                request,
                400,
                &json!({"error": format!("invalid takeover request: {e}")}),
            );
            return;
        }
    };
    if req.records.len() > TAKEOVER_MAX_ITEMS || req.confirmed_stopped.len() > TAKEOVER_MAX_ITEMS {
        write_json(
            request,
            400,
            &json!({"error": format!("at most {TAKEOVER_MAX_ITEMS} records and {TAKEOVER_MAX_ITEMS} proofs per takeover")}),
        );
        return;
    }
    let mut proofs = req.confirmed_stopped;
    // asked before the registry is locked: the call to the job-dispatcher takes as long as the network does
    if let Some(url) = state
        .job_dispatcher_url
        .as_ref()
        .filter(|_| state.verify_takeover)
    {
        use crate::failover::StopSource;
        let given = proofs.len();
        let mut kept = crate::failover::HttpStopProof::new(url, crate::job_dispatcher::token());
        proofs.retain(|p| kept.confirms_stopped(&p.owner, &p.mission_id, p.attempt));
        if proofs.len() < given {
            crate::log_line!(
                "takeover: {} of {given} proof(s) are not held by the job-dispatcher and do not count",
                given - proofs.len()
            );
        }
    }
    let report = {
        let mut reg = state.registry.lock().unwrap();
        crate::replica::takeover(&mut reg, &req.records, &proofs)
    };
    crate::log_line!(
        "takeover: {} adopted ({} requeued on proof, {} unconfirmed), {} already held, {} rejected",
        report.adopted.len(),
        report.requeued.len(),
        report.unconfirmed.len(),
        report.existing.len(),
        report.rejected.len()
    );
    write_json(request, 200, &serde_json::to_value(report).unwrap());
}

fn plan_view(state: &AppState, plan: &str) -> Option<crate::plan::PlanView> {
    let reg = state.registry.lock().unwrap();
    let stages: Vec<&crate::mission::Mission> = reg
        .all()
        .filter(|m| m.plan.as_deref() == Some(plan))
        .collect();
    crate::plan::view(plan, &stages)
}

fn handle_plan_get(request: tiny_http::Request, state: &AppState, id: &str) {
    match plan_view(state, id) {
        Some(view) => write_json(request, 200, &serde_json::to_value(view).unwrap()),
        None => write_json(request, 404, &json!({"error": format!("no plan {id:?}")})),
    }
}

fn handle_plan_list(request: tiny_http::Request, state: &AppState) {
    let ids: std::collections::BTreeSet<String> = {
        let reg = state.registry.lock().unwrap();
        reg.all().filter_map(|m| m.plan.clone()).collect()
    };
    let plans: Vec<serde_json::Value> = ids
        .iter()
        .filter_map(|id| plan_view(state, id))
        .map(|v| json!({"plan": v.plan, "status": v.status, "stages": v.stages.len()}))
        .collect();
    write_json(request, 200, &json!({"plans": plans}));
}

/// Returns a real, honest status string for the mission's own JSON
/// response - never silently swallowed, so a caller can tell "queued
/// for real routing" apart from "Job-Dispatcher wasn't configured/was
/// unreachable" without needing to read this server's own logs.
fn submit_to_job_dispatcher_if_configured(
    state: &AppState,
    mission_id: &str,
    spec: &JobSpec,
) -> serde_json::Value {
    let Some(base_url) = &state.job_dispatcher_url else {
        return json!({"submitted": false, "reason": "no --job-dispatcher-url configured"});
    };
    match job_dispatcher::submit_job(base_url, mission_id, spec) {
        Ok(()) => json!({"submitted": true}),
        Err(e) => json!({"submitted": false, "reason": e.to_string()}),
    }
}

/// `GET /missions`, optionally narrowed with `?state=Pending` (a state
/// name, case-insensitive) and paged with `?limit=N&offset=N`.
fn handle_list(request: tiny_http::Request, state: &AppState, url: &str) {
    let query = url.split_once('?').map(|(_, q)| q).unwrap_or("");
    let mut wanted_state: Option<String> = None;
    let mut limit = usize::MAX;
    let mut offset = 0usize;
    for pair in query.split('&').filter(|p| !p.is_empty()) {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        match key {
            "state" => wanted_state = Some(percent_decode(value).to_ascii_lowercase()),
            "limit" => limit = value.parse().unwrap_or(usize::MAX),
            "offset" => offset = value.parse().unwrap_or(0),
            _ => {}
        }
    }
    let reg = state.registry.lock().unwrap();
    let missions: Vec<_> = reg
        .all()
        .filter(|m| {
            wanted_state
                .as_deref()
                .is_none_or(|s| m.state_label().to_ascii_lowercase() == s)
        })
        .skip(offset)
        .take(limit)
        .collect();
    // the answer is written with the registry free: a slow reader must not hold it
    let body = json!({"missions": missions});
    drop(missions);
    drop(reg);
    write_json(request, 200, &body);
}

fn handle_get(request: tiny_http::Request, state: &AppState, id: &str) {
    let found = state
        .registry
        .lock()
        .unwrap()
        .get(id)
        .map(|m| serde_json::to_value(m).unwrap());
    match found {
        Some(m) => write_json(request, 200, &m),
        None => write_json(
            request,
            404,
            &json!({"error": format!("no mission {id:?}")}),
        ),
    }
}

#[derive(Deserialize)]
struct DispatchRequest {
    node: String,
}

fn handle_dispatch(request: tiny_http::Request, state: &AppState, id: &str, raw: &str) {
    if state.estop.engaged() {
        write_json(
            request,
            423,
            &json!({"error": "the global stop is engaged: nothing is dispatched or started until an administrator releases it", "estop": true}),
        );
        return;
    }
    // With a Job-Dispatcher configured it owns the assignment of missions to robots: a node chosen here would never reach it, it would
    // go on seeing the job as pending and hand it to another robot on its next pass, and the mission would be in two places at once.
    if state.job_dispatcher_url.is_some() {
        write_json(
            request,
            409,
            &json!({
                "error": "a job-dispatcher is configured and owns the assignment of missions to robots: use POST /missions/{id}/auto-dispatch",
                "assignmentOwner": "job-dispatcher",
            }),
        );
        return;
    }
    let req: DispatchRequest = match serde_json::from_str(raw) {
        Ok(r) => r,
        Err(e) => {
            write_json(
                request,
                400,
                &json!({"error": format!("malformed request JSON: {e}")}),
            );
            return;
        }
    };
    let mut reg = state.registry.lock().unwrap();
    if let Some(stage) = reg.get(id) {
        if let Some(waiting) =
            crate::plan::waiting_for(stage, |dep| reg.get(dep).map(|m| m.state.clone()))
        {
            drop(reg);
            write_json(
                request,
                409,
                &json!({"error": format!("this stage waits for {waiting:?}, which is not completed"), "waitingFor": waiting}),
            );
            return;
        }
    }
    let Some(mission) = reg.get_mut(id) else {
        write_json(
            request,
            404,
            &json!({"error": format!("no mission {id:?}")}),
        );
        return;
    };
    let outcome = mission.dispatch(req.node);
    if outcome.is_ok() {
        reg.persist();
    }
    match outcome {
        Ok(()) => write_json(
            request,
            200,
            &serde_json::to_value(reg.get(id).unwrap()).unwrap(),
        ),
        Err(e) => write_json(
            request,
            409,
            &json!({"error": e.to_string(), "transition": e}),
        ),
    }
}

/// The real "full chain" dispatch path: asks Job-Dispatcher to run one
/// real scheduling pass (`POST /dispatch` - tool-aware matching,
/// fairness by `Load`, the actual routing algorithm this project's own
/// `mission.rs` never had), then transitions this mission's LOCAL state
/// using whichever robot Job-Dispatcher's real algorithm assigned it -
/// never a caller-supplied node the way `POST /missions/:id/dispatch`
/// (manual override, kept unchanged above) still takes one directly.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GraspRequest {
    /// when the gripper closed, in Unix milliseconds: only readings taken from then on count
    #[serde(rename = "grippedAtMs")]
    gripped_at_ms: u64,
}

/// The grasp step of a mission in progress (see `grasp.rs`). It answers a verdict and notes on the mission whether the grip was verified.
fn handle_grasp_verify(request: tiny_http::Request, state: &AppState, id: &str, raw: &str) {
    let Some(config) = &state.grasp else {
        write_json(request, 404, &json!({"error": "not found"}));
        return;
    };
    let Ok(asked) = serde_json::from_str::<GraspRequest>(raw) else {
        write_json(
            request,
            400,
            &json!({"error": "the body must be {\"grippedAtMs\": <Unix milliseconds>}"}),
        );
        return;
    };
    let held = || {
        let registry = state.registry.lock().unwrap();
        registry.get(id).map(|m| (m.state.clone(), m.attempt))
    };
    let before = held();
    let node = match &before {
        None => {
            write_json(
                request,
                404,
                &json!({"error": format!("no mission {id:?}")}),
            );
            return;
        }
        Some((crate::mission::MissionState::InProgress { node }, _)) => node.clone(),
        Some(_) => {
            write_json(
                request,
                409,
                &json!({"error": "only a mission in progress has a grip to verify"}),
            );
            return;
        }
    };
    let Some(_pass) = state.grasp_gate.enter() else {
        write_json(
            request,
            409,
            &json!({"error": "another grasp is being verified"}),
        );
        return;
    };
    let mut verdict =
        crate::grasp::verify(config, &node, asked.gripped_at_ms, &crate::logging::now_ms);
    // what was read belongs to the robot that held the mission then; a mission that moved on, or a stop, voids it
    if held() != before || state.estop.engaged() {
        verdict.verdict = "unverified";
        verdict.action = "stop";
        verdict.reasons = vec!["mission_changed_or_stopped".to_string()];
    }
    {
        let mut reg = state.registry.lock().unwrap();
        // only on the mission as it was read: a dispatch or a hand-over in between makes the answer worth nothing
        if let Some(mission) = reg
            .get_mut(id)
            .filter(|m| Some((m.state.clone(), m.attempt)) == before)
        {
            mission.record_grasp(verdict.verdict == "verified" && verdict.action == "continue");
            reg.persist();
        }
    }
    write_json(
        request,
        200,
        &json!({"mission": id, "node": node, "verdict": verdict.verdict, "action": verdict.action, "reasons": verdict.reasons, "readings": verdict.readings}),
    );
}

fn handle_auto_dispatch(request: tiny_http::Request, state: &AppState, id: &str) {
    if state.estop.engaged() {
        write_json(
            request,
            423,
            &json!({"error": "the global stop is engaged: nothing is dispatched or started until an administrator releases it", "estop": true}),
        );
        return;
    }
    let Some(base_url) = &state.job_dispatcher_url else {
        write_json(
            request,
            503,
            &json!({"error": "no --job-dispatcher-url configured on this orchestrator"}),
        );
        return;
    };

    let pending_spec = {
        let reg = state.registry.lock().unwrap();
        match reg.get(id) {
            None => {
                write_json(
                    request,
                    404,
                    &json!({"error": format!("no mission {id:?}")}),
                );
                return;
            }
            Some(m) if matches!(m.state, crate::mission::MissionState::Pending) => {
                Some(m.spec.clone())
            }
            Some(_) => None,
        }
    };
    // A pending mission whose first submission never got through (the
    // dispatcher was down when it was added) has no job there to route.
    // The submission is idempotent, so doing it again is harmless.
    if let Some(spec) = pending_spec {
        if let Err(e) = job_dispatcher::submit_job(base_url, id, &spec) {
            write_json(
                request,
                502,
                &json!({"error": format!("job-dispatcher does not have the job and it could not be submitted: {e}")}),
            );
            return;
        }
    }

    let assignments = match job_dispatcher::run_dispatch(base_url) {
        Ok(a) => a,
        Err(e) => {
            write_json(
                request,
                502,
                &json!({"error": format!("job-dispatcher dispatch pass failed: {e}")}),
            );
            return;
        }
    };

    // a single /dispatch pass on Job-Dispatcher is its own real,
    // global scheduling algorithm - it can assign several jobs at once,
    // not just the one this caller asked about. Reconciling EVERY
    // returned assignment (not only the one matching `id`) keeps this
    // Orchestrator's own local mission state from diverging from what
    // Job-Dispatcher actually reserved: an assignment left unreconciled
    // here would show that OTHER mission as still "Queued" locally while
    // its robot is genuinely already busy on Job-Dispatcher's side.
    let mut result_for_caller: Option<Result<serde_json::Value, TransitionError>> = None;
    // Assignments of work this orchestrator already closed (a mission
    // cancelled while its job still sat in the queue, say) must not keep a
    // robot reserved: they are handed back below.
    let mut to_release: Vec<(String, bool)> = Vec::new();
    {
        let mut reg = state.registry.lock().unwrap();
        // a stop engaged while the network was waited for: nothing is applied and what was assigned is handed back
        if state.estop.engaged() {
            let held: Vec<_> = assignments
                .iter()
                .filter_map(|a| {
                    let mission = reg.get(&a.job_id)?;
                    Some((a.job_id.clone(), a.robot_id.clone(), mission.spec.clone()))
                })
                .collect();
            drop(reg);
            for (job_id, robot, spec) in held {
                if let Err(e) = job_dispatcher::requeue_job(base_url, &job_id, &robot, &spec) {
                    crate::log_line!(
                        "could not hand back job {job_id} assigned while the stop came: {e}"
                    );
                }
            }
            write_json(
                request,
                423,
                &json!({"error": "the global stop is engaged: nothing is dispatched or started until an administrator releases it", "estop": true}),
            );
            return;
        }
        for assignment in &assignments {
            let Some(mission) = reg.get_mut(&assignment.job_id) else {
                continue; // not one of THIS orchestrator's own missions - nothing local to reconcile
            };
            let was_terminal = mission.is_terminal();
            let dispatch_result = mission.dispatch(assignment.robot_id.clone());
            if was_terminal {
                to_release.push((assignment.job_id.clone(), false));
            }
            if assignment.job_id == id {
                result_for_caller =
                    Some(dispatch_result.map(|()| serde_json::to_value(&*mission).unwrap()));
            } else if let Err(e) = dispatch_result {
                // A real state mismatch worth an operator's attention,
                // but not this caller's own request to fail on - they
                // asked about `id`, not this other mission.
                crate::log_line!(
                    "could not reconcile job-dispatcher's assignment of {} to {}: {e}",
                    assignment.job_id,
                    assignment.robot_id
                );
            }
        }
        reg.persist();
    }
    for (job_id, success) in to_release {
        if let Err(e) = job_dispatcher::close_job(base_url, &job_id, success) {
            crate::log_line!("could not hand back job {job_id} that job-dispatcher assigned although the mission is closed: {e}"
            );
            state.close_outbox.mark_pending(&job_id, success);
        }
    }

    // No assignment in this pass, yet the dispatcher may hold the job already (the answer of an earlier pass was lost, or this
    // process restarted): the mission takes the robot it names.
    if result_for_caller.is_none() {
        if let Ok(crate::mission::JobHold::Held(robot)) = job_dispatcher::job_hold(base_url, id) {
            let mut reg = state.registry.lock().unwrap();
            if let Some(mission) = reg.get_mut(id).filter(|_| !state.estop.engaged()) {
                if mission.dispatch(robot).is_ok() {
                    result_for_caller = Some(Ok(serde_json::to_value(&*mission).unwrap()));
                    reg.persist();
                }
            }
        }
    }

    match result_for_caller {
        None => write_json(
            request,
            200,
            // A real, honest "not yet" - the mission is queued at
            // Job-Dispatcher, but no robot matched this pass (none
            // available/right tool right now) - reconsidered on a future
            // /dispatch call, same as Job-Dispatcher's own README already
            // documents for its own /dispatch endpoint.
            &json!({"assigned": false, "reason": "no matching robot on this dispatch pass"}),
        ),
        Some(Ok(mission_json)) => write_json(
            request,
            200,
            &json!({"assigned": true, "mission": mission_json}),
        ),
        Some(Err(e)) => write_json(
            request,
            409,
            &json!({"error": e.to_string(), "transition": e}),
        ),
    }
}

/// Asks Job-Dispatcher about every mission left `Unknown` (by a restart or a takeover). One it cannot answer for stays `Unknown`,
/// so it is not dispatched again, and is asked again on the next pass.
fn settle_unknown_missions(registry: &SharedRegistry, base_url: &str) {
    let unknown: Vec<String> = registry
        .lock()
        .unwrap()
        .all()
        .filter(|m| m.state_label() == "Unknown")
        .map(|m| m.id.clone())
        .collect();
    for id in unknown {
        let hold = match job_dispatcher::job_hold(base_url, &id) {
            Ok(hold) => hold,
            Err(e) => {
                crate::log_line!("mission {id} stays Unknown until job-dispatcher answers: {e}");
                continue;
            }
        };
        let mut reg = registry.lock().unwrap();
        if reg.get_mut(&id).is_some_and(|m| m.adopt(hold)) {
            reg.persist();
        }
    }
}

fn handle_start(request: tiny_http::Request, state: &AppState, id: &str, raw: &str) {
    if state.estop.engaged() {
        write_json(
            request,
            423,
            &json!({"error": "the global stop is engaged: nothing is dispatched or started until an administrator releases it", "estop": true}),
        );
        return;
    }
    let fence = match parse_fence(raw) {
        Ok(f) => f,
        Err(message) => {
            write_json(request, 400, &json!({"error": message}));
            return;
        }
    };
    let mut reg = state.registry.lock().unwrap();
    // again with the registry held: a stop may have come while this request waited for it
    if state.estop.engaged() {
        drop(reg);
        write_json(
            request,
            423,
            &json!({"error": "the global stop is engaged: nothing is dispatched or started until an administrator releases it", "estop": true}),
        );
        return;
    }
    let Some(mission) = reg.get_mut(id) else {
        write_json(
            request,
            404,
            &json!({"error": format!("no mission {id:?}")}),
        );
        return;
    };
    if let Err(e) = mission.check_fence(fence.attempt, fence.node.as_deref(), state.require_attempt)
    {
        write_json(
            request,
            fence_status(&e),
            &json!({"error": e.to_string(), "fence": e}),
        );
        return;
    }
    let outcome = mission.start();
    if outcome.is_ok() {
        reg.persist();
    }
    match outcome {
        Ok(()) => write_json(
            request,
            200,
            &serde_json::to_value(reg.get(id).unwrap()).unwrap(),
        ),
        Err(e) => write_json(
            request,
            409,
            &json!({"error": e.to_string(), "transition": e}),
        ),
    }
}

/// A mission's terminal outcome is committed locally first, and the
/// intent to confirm it to Job-Dispatcher is committed WITH it (the
/// registry is saved with `remote_close_confirmed = false` in the same
/// write, and the outbox gets its entry right after): a process that dies
/// between the outcome and the answer of Job-Dispatcher restarts with the
/// close still pending instead of forgetting it. Only once Job-Dispatcher
/// has taken the close do both records say it is confirmed.
///
/// `job_dispatcher::close_job()` is idempotent - retrying a close that
/// already went through, because only THIS side's confirmation got lost, is
/// always safe.
fn confirm_close_remotely(state: &AppState, id: &str, success: bool) {
    let Some(base_url) = &state.job_dispatcher_url else {
        return;
    };
    state.close_outbox.mark_pending(id, success);
    match job_dispatcher::close_job(base_url, id, success) {
        Ok(()) => mark_close_confirmed(&state.registry, &state.close_outbox, id),
        Err(e) => crate::log_line!("could not confirm the closing of mission {id} to job-dispatcher yet (it will be retried): {e}"
        ),
    }
}

fn mark_close_confirmed(registry: &SharedRegistry, outbox: &RemoteCloseOutbox, id: &str) {
    outbox.mark_confirmed(id);
    let mut reg = registry.lock().unwrap();
    if let Some(mission) = reg.get_mut(id) {
        mission.mark_remote_close_confirmed();
    }
    reg.persist();
}

/// Puts into the outbox every terminal mission the registry says is still
/// unconfirmed but the outbox does not know (a crash between the two writes).
fn adopt_unconfirmed_closes(registry: &SharedRegistry, outbox: &RemoteCloseOutbox) {
    let known: std::collections::HashSet<String> =
        outbox.pending().into_iter().map(|p| p.mission_id).collect();
    let reg = registry.lock().unwrap();
    for mission in reg.all() {
        if mission.is_terminal() && !mission.remote_close_confirmed && !known.contains(&mission.id)
        {
            outbox.mark_pending(
                &mission.id,
                matches!(
                    mission.state,
                    crate::mission::MissionState::Completed { .. }
                ),
            );
        }
    }
}

/// When each unconfirmed close may be tried again: a close that keeps
/// failing is retried after 30 s, 1 min, 2 min ... up to 30 min, instead of
/// every 30 s for ever.
#[derive(Default)]
struct RetrySchedule {
    entries: HashMap<String, (u32, Instant)>,
}

impl RetrySchedule {
    fn is_due(&self, id: &str, now: Instant) -> bool {
        self.entries.get(id).is_none_or(|(_, next)| now >= *next)
    }

    fn failed(&mut self, id: &str, now: Instant) {
        let attempts = self.entries.get(id).map_or(0, |(n, _)| *n) + 1;
        let wait = REMOTE_CLOSE_RETRY_INTERVAL
            .saturating_mul(1u32 << attempts.min(7))
            .min(REMOTE_CLOSE_MAX_BACKOFF);
        self.entries.insert(id.to_string(), (attempts, now + wait));
    }

    fn succeeded(&mut self, id: &str) {
        self.entries.remove(id);
    }
}

/// Tries every close still waiting for Job-Dispatcher, now.
///
/// The real worklist comes from `outbox` (see outbox.rs's own module doc), a
/// small durable JSON file independent of `MissionRegistry`'s own state, so
/// a fresh incarnation of this process still retries every mission the
/// outbox remembers, using the exact `success` value recorded when the close
/// was first attempted. `registry` is consulted only to keep a still-tracked
/// mission's own `remote_close_confirmed` field honest.
#[cfg(test)]
fn reconcile_pending_remote_closes(
    registry: &SharedRegistry,
    outbox: &RemoteCloseOutbox,
    base_url: &str,
) {
    reconcile_due(
        registry,
        outbox,
        base_url,
        &mut RetrySchedule::default(),
        Instant::now(),
    );
}

fn reconcile_due(
    registry: &SharedRegistry,
    outbox: &RemoteCloseOutbox,
    base_url: &str,
    schedule: &mut RetrySchedule,
    now: Instant,
) {
    for entry in outbox.pending() {
        if !schedule.is_due(&entry.mission_id, now) {
            continue;
        }
        match job_dispatcher::close_job(base_url, &entry.mission_id, entry.success) {
            Ok(()) => {
                schedule.succeeded(&entry.mission_id);
                mark_close_confirmed(registry, outbox, &entry.mission_id);
            }
            Err(_) => schedule.failed(&entry.mission_id, now),
        }
    }
}

fn handle_complete(request: tiny_http::Request, state: &AppState, id: &str, raw: &str) {
    let fence = match parse_fence(raw) {
        Ok(f) => f,
        Err(message) => {
            write_json(request, 400, &json!({"error": message}));
            return;
        }
    };
    let result = {
        let mut reg = state.registry.lock().unwrap();
        let Some(mission) = reg.get_mut(id) else {
            write_json(
                request,
                404,
                &json!({"error": format!("no mission {id:?}")}),
            );
            return;
        };
        if let Err(e) =
            mission.check_fence(fence.attempt, fence.node.as_deref(), state.require_attempt)
        {
            write_json(
                request,
                fence_status(&e),
                &json!({"error": e.to_string(), "fence": e}),
            );
            return;
        }
        if !state.complete_without_grasp
            && matches!(
                mission.state,
                crate::mission::MissionState::InProgress { .. }
            )
            && !mission.grasp_verified()
        {
            let (code, error) = if state.grasp.is_some() {
                ("not_verified", "the grip of this mission is not verified: ask POST /missions/{id}/grasp-verify and complete it once the answer is \"verified\"")
            } else {
                ("no_source", "a mission is completed only with a verified grip and no source of gripper readings is configured: set up grasp_verification, or set grasp_verification.require_for_completion to false")
            };
            write_json(request, 409, &json!({"error": error, "grasp": code}));
            return;
        }
        let outcome = mission.complete();
        if outcome.is_ok() && state.job_dispatcher_url.is_some() {
            mission.mark_remote_close_pending();
        }
        if outcome.is_ok() {
            reg.persist();
        }
        outcome
    };
    match result {
        Ok(()) => {
            // tells Job-Dispatcher this job reached its real terminal
            // outcome, so it frees the robot's reservation instead of
            // continuing to believe it's still assigned to a mission this
            // Orchestrator already closed out locally. The lock is dropped
            // first: a slow Job-Dispatcher never stalls the registry.
            confirm_close_remotely(state, id, true);
            // Re-serialized AFTER the call, so the response's own
            // remote_close_confirmed field is accurate.
            let mission_json =
                serde_json::to_value(state.registry.lock().unwrap().get(id).unwrap()).unwrap();
            write_json(request, 200, &mission_json);
        }
        Err(e) => write_json(
            request,
            409,
            &json!({"error": e.to_string(), "transition": e}),
        ),
    }
}

fn handle_cancel(request: tiny_http::Request, state: &AppState, id: &str) {
    let result = {
        let mut reg = state.registry.lock().unwrap();
        let Some(mission) = reg.get_mut(id) else {
            write_json(
                request,
                404,
                &json!({"error": format!("no mission {id:?}")}),
            );
            return;
        };
        let outcome = mission.cancel();
        if outcome == Ok(CancelOutcome::Cancelled) && state.job_dispatcher_url.is_some() {
            mission.mark_remote_close_pending();
        }
        if outcome.is_ok() {
            reg.persist();
        }
        outcome
    };
    match result {
        Ok(outcome) => {
            // same real confirmation as handle_complete, but only for a
            // FRESH cancellation (CancelOutcome::Cancelled) - a no-op
            // re-cancel of an already-cancelled mission has nothing new to
            // confirm to Job-Dispatcher.
            if outcome == CancelOutcome::Cancelled {
                confirm_close_remotely(state, id, false);
            }
            let mission_json =
                serde_json::to_value(state.registry.lock().unwrap().get(id).unwrap()).unwrap();
            write_json(
                request,
                200,
                &json!({"outcome": outcome, "mission": mission_json}),
            );
        }
        Err(e) => write_json(
            request,
            409,
            &json!({"error": e.to_string(), "transition": e}),
        ),
    }
}

#[derive(Deserialize)]
struct FailRequest {
    reason: String,
    #[serde(default)]
    attempt: Option<u32>,
    #[serde(default)]
    node: Option<String>,
}

fn handle_fail(request: tiny_http::Request, state: &AppState, id: &str, raw: &str) {
    let req: FailRequest = match serde_json::from_str(raw) {
        Ok(r) => r,
        Err(e) => {
            write_json(
                request,
                400,
                &json!({"error": format!("malformed request JSON: {e}")}),
            );
            return;
        }
    };
    let outcome = {
        let mut reg = state.registry.lock().unwrap();
        let Some(mission) = reg.get_mut(id) else {
            write_json(
                request,
                404,
                &json!({"error": format!("no mission {id:?}")}),
            );
            return;
        };
        if let Err(e) = mission.check_fence(req.attempt, req.node.as_deref(), state.require_attempt)
        {
            write_json(
                request,
                fence_status(&e),
                &json!({"error": e.to_string(), "fence": e}),
            );
            return;
        }
        let outcome = mission.fail(req.reason);
        if outcome.is_ok() && state.job_dispatcher_url.is_some() {
            mission.mark_remote_close_pending();
        }
        if outcome.is_ok() {
            reg.persist();
        }
        outcome
    };
    match outcome {
        Ok(()) => {
            // fail() only ever returns Ok(()) for a FRESH transition (it
            // refuses outright - Err - once the mission is already
            // terminal), so unlike handle_cancel there is no
            // already-failed case to skip here.
            confirm_close_remotely(state, id, false);
            write_json(
                request,
                200,
                &serde_json::to_value(state.registry.lock().unwrap().get(id).unwrap()).unwrap(),
            );
        }
        Err(e) => write_json(
            request,
            409,
            &json!({"error": e.to_string(), "transition": e}),
        ),
    }
}

/// What a healer shows with a recovery request: the lease it holds, who it is and the token of the grant.
struct LeaseClaim {
    name: String,
    holder: String,
    token: Option<u64>,
}

fn header_text(request: &tiny_http::Request, field: &'static str) -> Option<String> {
    request
        .headers()
        .iter()
        .find(|h| h.field.equiv(field))
        .map(|h| h.value.as_str().trim().to_string())
        .filter(|v| !v.is_empty())
}

/// The lease named in `X-Healer-Lease`, with `X-Healer-Id` and `X-Healer-Token`.
fn lease_claim(request: &tiny_http::Request) -> Option<LeaseClaim> {
    let name = header_text(request, "X-Healer-Lease")?;
    Some(LeaseClaim {
        name,
        holder: header_text(request, "X-Healer-Id").unwrap_or_default(),
        token: header_text(request, "X-Healer-Token").and_then(|t| t.parse().ok()),
    })
}

fn lease_json(name: &str, lease: &crate::lease::Lease, now: u64) -> serde_json::Value {
    json!({
        "lease": name,
        "holder": lease.holder,
        "token": lease.token,
        "expiresAtMs": lease.expires_at_ms,
        "expiresInMs": lease.expires_at_ms.saturating_sub(now),
    })
}

/// `GET /leases`: the leases that have not expired.
fn handle_lease_list(request: tiny_http::Request, state: &AppState) {
    let now = crate::logging::now_ms();
    let active = state.leases.lock().unwrap().active(now);
    let list: Vec<serde_json::Value> = active.iter().map(|(n, l)| lease_json(n, l, now)).collect();
    write_json(
        request,
        200,
        &json!({"leases": list, "requireHealerLease": state.require_healer_lease}),
    );
}

/// `POST /leases/{name}/acquire|renew|release` with `{"holder": "...", "token": N, "ttlMs": N}` (the token is for renew and release).
fn handle_lease(
    request: tiny_http::Request,
    state: &AppState,
    name: &str,
    action: &str,
    raw: &str,
) {
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Body {
        holder: String,
        #[serde(default)]
        token: Option<u64>,
        #[serde(default, rename = "ttlMs")]
        ttl_ms: Option<u64>,
    }
    let body: Body = match serde_json::from_str(raw) {
        Ok(b) => b,
        Err(e) => {
            write_json(
                request,
                400,
                &json!({"error": format!("invalid lease request: {e}")}),
            );
            return;
        }
    };
    let now = crate::logging::now_ms();
    let max = state.lease_max_ttl_ms;
    let result = {
        let mut table = state.leases.lock().unwrap();
        match action {
            "acquire" => table
                .acquire(name, &body.holder, body.ttl_ms, max, now)
                .map(Some),
            "renew" => match body.token {
                Some(token) => table
                    .renew(name, &body.holder, token, body.ttl_ms, max, now)
                    .map(Some),
                None => Err(crate::lease::LeaseError::Invalid(
                    "renew needs the token of the grant".into(),
                )),
            },
            _ => match body.token {
                Some(token) => table.release(name, &body.holder, token, now).map(|_| None),
                None => Err(crate::lease::LeaseError::Invalid(
                    "release needs the token of the grant".into(),
                )),
            },
        }
    };
    match result {
        Ok(Some(lease)) => {
            if action == "acquire" {
                crate::log_line!(
                    "lease {name} granted to {} (token {})",
                    lease.holder,
                    lease.token
                );
            }
            write_json(request, 200, &lease_json(name, &lease, now));
        }
        Ok(None) => {
            crate::log_line!("lease {name} released by {}", body.holder);
            write_json(request, 200, &json!({"lease": name, "released": true}));
        }
        Err(crate::lease::LeaseError::Held {
            holder,
            expires_at_ms,
        }) => write_json(
            request,
            409,
            &json!({"error": format!("the lease is held by {holder}"), "holder": holder, "expiresAtMs": expires_at_ms}),
        ),
        Err(crate::lease::LeaseError::NotHolder(why)) => {
            write_json(request, 409, &json!({"error": why}))
        }
        Err(crate::lease::LeaseError::Full) => {
            write_json(request, 503, &json!({"error": "too many leases are held"}))
        }
        Err(e) => write_json(request, 400, &json!({"error": e.to_string()})),
    }
}

/// Why this recovery request must be refused for lack of the lease, or `None` when it may go on. A healer shows the lease it holds; a
/// request with no lease is accepted only while no healer lease is held and the lease is not required.
fn recover_lease_problem(state: &AppState, claim: &Option<LeaseClaim>) -> Option<String> {
    let now = crate::logging::now_ms();
    let table = state.leases.lock().unwrap();
    match claim {
        Some(c) => {
            if !c.name.starts_with(crate::lease::HEALER_PREFIX) {
                return Some(format!(
                    "the lease of a healer is named {}<cell>",
                    crate::lease::HEALER_PREFIX
                ));
            }
            let Some(token) = c.token else {
                return Some("X-Healer-Token is missing or is not a number".into());
            };
            table
                .check(&c.name, &c.holder, token, now)
                .err()
                .map(|e| e.to_string())
        }
        None if state.require_healer_lease => {
            Some("a recovery needs the lease of a healer (X-Healer-Lease)".into())
        }
        None if table.healer_lease_active(now) => Some(
            "a healer holds the lease of its cell: a recovery without the lease is refused".into(),
        ),
        None => None,
    }
}

/// `GET /nodes/:node/jobs`: the jobs JOB-DISPATCHER holds for one robot, read with `GET /jobs?robot=` so the whole queue is not
/// downloaded. Read-only; `503` while no dispatcher is configured and `502` when it cannot be asked.
fn handle_node_jobs(request: tiny_http::Request, state: &AppState, node: &str) {
    let Some(base_url) = &state.job_dispatcher_url else {
        write_json(
            request,
            503,
            &json!({"error": "no job-dispatcher is configured"}),
        );
        return;
    };
    match job_dispatcher::jobs_for_robot(base_url, node) {
        Ok(jobs) => {
            let jobs: Vec<serde_json::Value> = jobs
                .into_iter()
                .map(|j| json!({"id": j.id, "status": j.status, "attempt": j.attempt}))
                .collect();
            write_json(request, 200, &json!({"node": node, "jobs": jobs}));
        }
        Err(e) => write_json(
            request,
            502,
            &json!({"error": format!("the job-dispatcher could not be asked: {e}")}),
        ),
    }
}

fn handle_recover(
    request: tiny_http::Request,
    state: &AppState,
    node: &str,
    claim: Option<LeaseClaim>,
) {
    if let Some(problem) = recover_lease_problem(state, &claim) {
        crate::log_line!("recovery of {node} refused: {problem}");
        write_json(
            request,
            409,
            &json!({"error": problem, "rejected": "not_lease_holder"}),
        );
        return;
    }
    // NODE-HEALING names the node it watches (a service); the missions carry the id of the robot they were dispatched to: the table of the configuration joins them
    let robot = crate::config::robot_for_node(&state.node_robots, node).to_string();
    let node = robot.as_str();
    let requeued: Vec<(String, JobSpec)> = {
        let mut reg = state.registry.lock().unwrap();
        let ids = reg.recover_node_unavailable(node);
        ids.into_iter()
            .map(|id| {
                let spec = reg.get(&id).map(|m| m.spec.clone()).unwrap_or_default();
                (id, spec)
            })
            .collect()
    };
    // Job-Dispatcher is told too, after the lock is dropped, so it does not
    // keep the job assigned to the node that just went away (and holds
    // that node's robot unavailable until it reports in again). Best-effort,
    // same reasoning as every other job_dispatcher.rs call: the registry
    // above is already the real source of truth for mission state.
    let mut not_notified: Vec<String> = Vec::new();
    if let Some(base_url) = &state.job_dispatcher_url {
        for (mission_id, spec) in &requeued {
            if let Err(e) = job_dispatcher::requeue_job(base_url, mission_id, node, spec) {
                crate::log_line!(
                    "could not notify job-dispatcher to requeue mission {mission_id}: {e}"
                );
                not_notified.push(mission_id.clone());
            }
        }
    }
    let requeued: Vec<String> = requeued.into_iter().map(|(id, _)| id).collect();
    write_json(
        request,
        200,
        &json!({"requeuedMissions": requeued, "jobDispatcherNotNotified": not_notified, "robot": robot}),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpStream;
    use std::thread;

    /// Real, reproducible flake found here (not a theory): every test in
    /// this module binds its own real OS-assigned TCP port(s)
    /// (`start_test_server`/`fake_job_dispatcher`) and makes real
    /// blocking socket calls against them. `cargo test`'s default
    /// multi-threaded runner fires all of them at once, and under enough
    /// concurrent raw-socket traffic on this dev machine,
    /// `add_submits_the_real_mission_to_job_dispatcher_when_configured`
    /// intermittently saw its own `ureq::post` to its own
    /// `fake_job_dispatcher` fail as a transport error (reproduced with
    /// `cargo test --all-targets`, disappeared every time under
    /// `--test-threads=1`) - real OS/scheduler contention between this
    /// file's own tests, not a production bug (the exact same
    /// `submit_job` code path is what a real, unhurried single request
    /// already exercises correctly). Serializing this file's own tests
    /// behind one lock removes the contention at its real source instead
    /// of adding a retry to production code for a problem production
    /// never actually has.
    fn net_test_lock() -> std::sync::MutexGuard<'static, ()> {
        static LOCK: Mutex<()> = Mutex::new(());
        match LOCK.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    fn start_test_server() -> u16 {
        start_test_server_with_job_dispatcher(None)
    }

    fn start_test_server_with_job_dispatcher(job_dispatcher_url: Option<String>) -> u16 {
        start_test_server_with(job_dispatcher_url, ServerOptions::default())
    }

    /// A test server that completes missions without a verified grip, for the tests about everything else.
    fn start_test_server_with(job_dispatcher_url: Option<String>, options: ServerOptions) -> u16 {
        start_test_server_exactly(
            job_dispatcher_url,
            ServerOptions {
                complete_without_grasp: true,
                ..options
            },
        )
    }

    fn start_test_server_exactly(
        job_dispatcher_url: Option<String>,
        options: ServerOptions,
    ) -> u16 {
        let server = bind("127.0.0.1:0").expect("bind on an OS-assigned port must succeed");
        let port = server
            .server_addr()
            .to_ip()
            .expect("tiny_http always binds a real IP socket for an http:// server")
            .port();
        // A real, per-test-unique outbox path (the bound port is already
        // unique per test) - these tests run concurrently, so sharing one
        // file would have them corrupt each other's persisted state.
        let outbox_path =
            std::env::temp_dir().join(format!("orchestrator-server-test-outbox-{port}.json"));
        // a port can come round again in a later run: never inherit its files
        let _ = std::fs::remove_file(&outbox_path);
        let close_outbox = RemoteCloseOutbox::load(outbox_path)
            .expect("a fresh test outbox path must always load cleanly");
        // Same per-port-unique real path convention as the outbox above,
        // for the same reason - concurrent tests must never share one
        // missions.json.
        let missions_path =
            std::env::temp_dir().join(format!("orchestrator-server-test-missions-{port}.json"));
        let _ = std::fs::remove_file(&missions_path);
        let registry = MissionRegistry::load(missions_path)
            .expect("a fresh test registry path must always load cleanly");
        thread::spawn(move || run(server, job_dispatcher_url, close_outbox, registry, options));
        port
    }

    /// A tiny, real fake Job-Dispatcher answering every request the same
    /// way, forever (unlike job_dispatcher.rs's own single-shot fake) -
    /// this module's own tests need to survive both the /jobs/submit
    /// call handle_add makes AND a later /dispatch call in the same test.
    ///
    /// A single, non-looping `stream.read()` would answer too early:
    /// `ureq`'s own `send_string()` can write a request's headers and body
    /// as separate TCP writes, so a real client (Orchestrator's own
    /// `job_dispatcher::run_dispatch`/`submit_job`) racing this fake
    /// server could have its socket closed mid-write. That race is the
    /// cause of the transport-error flake of
    /// `add_submits_the_real_mission_to_job_dispatcher_when_configured`
    /// that `net_test_lock` above only reduces (it covers the
    /// contention between tests). `read_full_request` below loops
    /// until it has actually seen the full request (headers, plus every
    /// declared `Content-Length` body byte) before ever answering - the
    /// same approach as `job_dispatcher.rs`'s own `fake_server` test helper.
    fn read_full_request(stream: &mut TcpStream) -> Vec<u8> {
        let mut raw = Vec::new();
        let mut buf = [0u8; 4096];
        let header_end = loop {
            let n = stream.read(&mut buf).unwrap_or(0);
            if n == 0 {
                return raw;
            }
            raw.extend_from_slice(&buf[..n]);
            if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos + 4;
            }
        };

        let headers = String::from_utf8_lossy(&raw[..header_end]);
        let content_length: usize = headers
            .lines()
            .find_map(|line| {
                line.to_ascii_lowercase()
                    .strip_prefix("content-length:")
                    .map(|v| v.trim().to_string())
            })
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);

        while raw.len() < header_end + content_length {
            let n = stream.read(&mut buf).unwrap_or(0);
            if n == 0 {
                break;
            }
            raw.extend_from_slice(&buf[..n]);
        }
        raw
    }

    fn fake_job_dispatcher(status: u16, body: &'static str) -> String {
        let (url, _rx) = fake_job_dispatcher_capturing(status, body);
        url
    }

    /// Same real, always-answering fake as `fake_job_dispatcher`, but also
    /// reports every real request it received (method + path + body) so a
    /// test can assert Orchestrator actually made the specific call it
    /// claims to (e.g. a real `POST /jobs/complete` with the right
    /// `id`/`success`), not just that its own local state changed.
    fn fake_job_dispatcher_capturing(
        status: u16,
        body: &'static str,
    ) -> (String, std::sync::mpsc::Receiver<String>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (tx, rx) = std::sync::mpsc::channel();
        thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let raw = read_full_request(&mut stream);
                let _ = tx.send(String::from_utf8_lossy(&raw).to_string());
                let response = format!(
                    "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes());
            }
        });
        (format!("http://127.0.0.1:{port}"), rx)
    }

    /// A fake Job-Dispatcher that answers each request according to what was
    /// asked (`handler` gets the whole request text and returns the status and
    /// body), and reports every request it received, in order.
    fn fake_job_dispatcher_routing(
        handler: impl Fn(&str) -> (u16, &'static str) + Send + 'static,
    ) -> (String, std::sync::mpsc::Receiver<String>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (tx, rx) = std::sync::mpsc::channel();
        thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let raw = String::from_utf8_lossy(&read_full_request(&mut stream)).to_string();
                let (status, body) = handler(&raw);
                let _ = tx.send(raw);
                let response = format!(
                    "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes());
            }
        });
        (format!("http://127.0.0.1:{port}"), rx)
    }

    /// What a Job-Dispatcher answers while it holds the job `m1` in `status`
    /// (assigned to `arm-3` when a robot has it).
    fn jd_holding(status: &'static str) -> impl Fn(&str) -> (u16, &'static str) + Send + 'static {
        move |req: &str| {
            if req.starts_with("GET /jobs/m1 ") {
                match status {
                    "assigned" => (
                        200,
                        r#"{"ID":"m1","Status":"assigned","AssignedRobot":"arm-3"}"#,
                    ),
                    _ => (200, r#"{"ID":"m1","Status":"pending","AssignedRobot":""}"#),
                }
            } else if req.starts_with("POST /jobs/submit") {
                (201, r#"{"ID":"m1","Status":"pending","result":"created"}"#)
            } else {
                (200, r#"{"ID":"m1"}"#)
            }
        }
    }

    /// A Job-Dispatcher whose dispatch pass assigns `m1` to `robot`, for tests that need a dispatched mission now that the
    /// orchestrator no longer assigns by hand while a job-dispatcher is configured. With `healthy` false it answers every
    /// other call (except the job submission) with a 500.
    fn jd_assigning(
        robot: &'static str,
        healthy: bool,
    ) -> impl Fn(&str) -> (u16, &'static str) + Send + 'static {
        let holding = jd_holding("assigned");
        move |req: &str| {
            if req.starts_with("POST /dispatch") {
                return if robot == "node-a" {
                    (200, r#"[{"JobID":"m1","RobotID":"node-a"}]"#)
                } else {
                    (200, r#"[{"JobID":"m1","RobotID":"arm-3"}]"#)
                };
            }
            if !healthy && !req.starts_with("POST /jobs/submit") {
                return (500, r#"{"error":"unavailable"}"#);
            }
            holding(req)
        }
    }

    /// Everything the fake received so far, once it has been quiet for a moment.
    fn drain(rx: &std::sync::mpsc::Receiver<String>) -> Vec<String> {
        let mut seen = Vec::new();
        while let Ok(r) = rx.recv_timeout(std::time::Duration::from_millis(250)) {
            seen.push(r);
        }
        seen
    }

    #[test]
    fn the_grasp_step_is_unknown_when_off_and_never_verifies_without_telemetry() {
        let port = start_test_server();
        post(port, "/missions", r#"{"id":"m1"}"#);
        assert_eq!(post(port, "/missions/m1/grasp-verify", "{}").0, 404);

        let options = ServerOptions {
            grasp: Some(crate::grasp::GraspConfig {
                planner_url: "http://127.0.0.1:1".into(),
                planner_token: None,
                datalake_url: "http://127.0.0.1:1".into(),
                datalake_token: None,
                kind: "gripper_state".into(),
                fields: vec!["vacuum_kpa".into()],
                sources: Default::default(),
                max_age_ms: 500,
                timeout: std::time::Duration::from_millis(500),
                camera: None,
                combined: false,
            }),
            ..ServerOptions::default()
        };
        let port = start_test_server_with(None, options);
        post(port, "/missions", r#"{"id":"m1"}"#);
        let body = format!(r#"{{"grippedAtMs":{}}}"#, crate::logging::now_ms());
        assert_eq!(post(port, "/missions/nope/grasp-verify", &body).0, 404);
        assert_eq!(post(port, "/missions/m1/grasp-verify", &body).0, 409);
        post(port, "/missions/m1/dispatch", r#"{"node":"arm-1"}"#);
        post(port, "/missions/m1/start", "");
        assert_eq!(post(port, "/missions/m1/grasp-verify", "{}").0, 400);
        let (status, answer) = post(port, "/missions/m1/grasp-verify", &body);
        assert_eq!(status, 200);
        assert!(answer.contains(r#""verdict":"unverified""#), "{answer}");
        assert!(answer.contains(r#""action":"stop""#), "{answer}");
    }

    #[test]
    fn a_mission_is_not_completed_without_a_verified_grip() {
        // no source of readings: nothing can be completed, and the mission stays in progress
        let port = start_test_server_exactly(None, ServerOptions::default());
        post(port, "/missions", r#"{"id":"m1"}"#);
        post(port, "/missions/m1/dispatch", r#"{"node":"arm-1"}"#);
        post(port, "/missions/m1/start", "");
        let (status, answer) = post(port, "/missions/m1/complete", "");
        assert_eq!(status, 409, "{answer}");
        assert!(answer.contains(r#""grasp":"no_source""#), "{answer}");
        assert!(request(port, "GET", "/missions/m1", "")
            .1
            .contains("InProgress"));
        // it can still be failed
        assert_eq!(
            post(port, "/missions/m1/fail", r#"{"reason":"dropped"}"#).0,
            200
        );
    }

    #[test]
    fn only_the_current_attempt_counts_as_verified() {
        let mut mission = crate::mission::Mission::new("m1");
        mission.dispatch("arm-1").unwrap();
        assert!(!mission.grasp_verified());
        mission.record_grasp(true);
        assert!(mission.grasp_verified());
        mission.record_grasp(false);
        assert!(!mission.grasp_verified());
        mission.record_grasp(true);
        mission.recover_from_unavailable_node("arm-1");
        mission.dispatch("arm-2").unwrap();
        assert!(!mission.grasp_verified());
    }

    fn request(port: u16, method: &str, path: &str, body: &str) -> (u16, String) {
        request_with_auth(port, method, path, body, None)
    }

    fn request_with_auth(
        port: u16,
        method: &str,
        path: &str,
        body: &str,
        token: Option<&str>,
    ) -> (u16, String) {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("connect must succeed");
        let auth = token
            .map(|t| format!("Authorization: Bearer {t}\r\n"))
            .unwrap_or_default();
        let raw_request = format!(
            "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\n{auth}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(raw_request.as_bytes()).unwrap();
        let mut raw = String::new();
        stream.read_to_string(&mut raw).unwrap();
        let (headers, resp_body) = raw.split_once("\r\n\r\n").unwrap_or((raw.as_str(), ""));
        let status_line = headers.lines().next().unwrap_or("");
        let status: u16 = status_line
            .split_whitespace()
            .nth(1)
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        (status, resp_body.to_string())
    }

    fn post(port: u16, path: &str, body: &str) -> (u16, String) {
        request(port, "POST", path, body)
    }
    fn get(port: u16, path: &str) -> (u16, String) {
        request(port, "GET", path, "")
    }

    #[test]
    fn an_operation_of_the_sdk_becomes_a_mission_with_the_spec_of_its_params() {
        let request = parse_add_request(
            r#"{"schema_version":"1.0","operation_id":"plan-abc","correlation_id":"c","kind":"execute_plan","target":{"kind":"cell","id":"cell-2"},"status":"received","requested_at_utc":"2024-01-01T00:00:00Z","updated_at_utc":"2024-01-01T00:00:00Z","params":{"priority":4,"required_tool":"Laser","location":"cell-2","depends_on":["prep"],"steps":[]}}"#,
        )
        .unwrap();
        assert_eq!(request.id, "plan-abc");
        assert_eq!(request.priority, 4);
        assert_eq!(request.required_tool, "Laser");
        assert_eq!(request.location, "cell-2");
        assert_eq!(request.depends_on, vec!["prep".to_string()]);
        // the keys the planner does not set stay at their defaults
        let bare = parse_add_request(
            r#"{"schema_version":"1.0","operation_id":"plan-x","status":"received","params":{}}"#,
        )
        .unwrap();
        assert_eq!(
            (
                bare.priority,
                bare.required_tool.as_str(),
                bare.depends_on.len()
            ),
            (0, "", 0)
        );
        // a plain mission is read as before
        let plain = parse_add_request(r#"{"id":"m1","priority":9}"#).unwrap();
        assert_eq!((plain.id.as_str(), plain.priority), ("m1", 9));
    }

    #[test]
    fn an_operation_that_requires_approval_is_refused_without_a_proof() {
        let refused = parse_add_request(
            r#"{"schema_version":"1.0","operation_id":"plan-x","status":"received","params":{"requires_approval":true,"fingerprint":"f"}}"#,
        );
        assert!(refused.err().unwrap().contains("requires an approval"));
    }

    #[test]
    fn an_operation_that_is_not_new_or_not_well_formed_is_refused() {
        let with = |schema: &str, status: &str, params: &str| {
            parse_add_request(&format!(
                r#"{{"schema_version":"{schema}","operation_id":"plan-x","status":"{status}","params":{params}}}"#
            ))
        };
        assert!(with("1.0", "received", "{}").is_ok());
        assert!(with("2.0", "received", "{}")
            .unwrap_err()
            .contains("schema_version"));
        for status in [
            "authorized",
            "queued",
            "sent",
            "confirmed",
            "terminated",
            "rejected",
        ] {
            assert!(
                with("1.0", status, "{}").unwrap_err().contains("received"),
                "{status}"
            );
        }
        assert!(with("1.0", "received", "[]")
            .unwrap_err()
            .contains("params"));
        assert!(with("1.0", "received", r#"{"priority":"high"}"#)
            .unwrap_err()
            .contains("priority"));
        assert!(with("1.0", "received", r#"{"priority":99999999999}"#)
            .unwrap_err()
            .contains("priority"));
        assert!(with("1.0", "received", r#"{"required_tool":3}"#)
            .unwrap_err()
            .contains("required_tool"));
        assert!(with("1.0", "received", r#"{"depends_on":"prep"}"#)
            .unwrap_err()
            .contains("depends_on"));
        assert!(with("1.0", "received", r#"{"depends_on":["a",1]}"#)
            .unwrap_err()
            .contains("depends_on"));
        assert!(parse_add_request(
            r#"{"operation_id":7,"schema_version":"1.0","status":"received","params":{}}"#
        )
        .is_err());
        assert!(parse_add_request("not json")
            .unwrap_err()
            .contains("malformed"));
    }

    #[test]
    fn post_missions_takes_an_operation_and_posting_it_again_is_the_same_mission() {
        let port = start_test_server();
        let operation = r#"{"schema_version":"1.0","operation_id":"plan-abc","status":"received","params":{"priority":3}}"#;
        let (status, body) = post(port, "/missions", operation);
        assert_eq!(status, 200, "{body}");
        assert!(body.contains("\"id\":\"plan-abc\""), "{body}");
        assert_eq!(post(port, "/missions", operation).0, 200);
        let (_, list) = get(port, "/missions");
        assert_eq!(list.matches("plan-abc").count(), 1, "{list}");
        let sent =
            r#"{"schema_version":"1.0","operation_id":"plan-def","status":"sent","params":{}}"#;
        assert_eq!(post(port, "/missions", sent).0, 400);
    }

    #[test]
    fn add_mission_starts_pending() {
        let _guard = net_test_lock();
        let port = start_test_server();
        let (status, body) = post(port, "/missions", r#"{"id":"m1"}"#);
        assert_eq!(status, 200);
        assert!(body.contains("\"Pending\""));
    }

    #[test]
    fn full_happy_path_via_http() {
        let _guard = net_test_lock();
        let port = start_test_server();
        post(port, "/missions", r#"{"id":"m1"}"#);
        let (status, body) = post(port, "/missions/m1/dispatch", r#"{"node":"node-a"}"#);
        assert_eq!(status, 200);
        assert!(body.contains("Dispatched"));
        assert!(body.contains("node-a"));

        let (status, body) = post(port, "/missions/m1/start", "");
        assert_eq!(status, 200);
        assert!(body.contains("InProgress"));

        let (status, body) = post(port, "/missions/m1/complete", "");
        assert_eq!(status, 200);
        assert!(body.contains("Completed"));
    }

    #[test]
    fn invalid_transition_is_409() {
        let _guard = net_test_lock();
        let port = start_test_server();
        post(port, "/missions", r#"{"id":"m1"}"#);
        // start before dispatch is invalid - still Pending.
        let (status, body) = post(port, "/missions/m1/start", "");
        assert_eq!(status, 409);
        assert!(body.contains("Pending"));
    }

    #[test]
    fn cancel_is_idempotent_via_http() {
        let _guard = net_test_lock();
        let port = start_test_server();
        post(port, "/missions", r#"{"id":"m1"}"#);
        let (status, body) = post(port, "/missions/m1/cancel", "");
        assert_eq!(status, 200);
        assert!(body.contains("\"Cancelled\""));
        let (status, body) = post(port, "/missions/m1/cancel", "");
        assert_eq!(status, 200);
        assert!(body.contains("AlreadyCancelled"));
    }

    #[test]
    fn fail_records_a_reason() {
        let _guard = net_test_lock();
        let port = start_test_server();
        post(port, "/missions", r#"{"id":"m1"}"#);
        let (status, body) = post(port, "/missions/m1/fail", r#"{"reason":"no healthy node"}"#);
        assert_eq!(status, 200);
        assert!(body.contains("no healthy node"));
    }

    #[test]
    fn recover_requeues_only_missions_on_the_affected_node() {
        let _guard = net_test_lock();
        let port = start_test_server();
        post(port, "/missions", r#"{"id":"m1"}"#);
        post(port, "/missions", r#"{"id":"m2"}"#);
        post(port, "/missions/m1/dispatch", r#"{"node":"node-a"}"#);
        post(port, "/missions/m2/dispatch", r#"{"node":"node-b"}"#);

        let (status, body) = post(port, "/nodes/node-a/recover", "");
        assert_eq!(status, 200);
        assert!(body.contains("m1"), "{body}");
        assert!(!body.contains("m2"));

        let (_, m1_body) = get(port, "/missions/m1");
        assert!(m1_body.contains("\"Pending\""));
    }

    #[test]
    fn recover_by_the_name_of_a_watched_service_requeues_the_missions_of_its_robot() {
        let _guard = net_test_lock();
        let mut table = std::collections::BTreeMap::new();
        table.insert("hydra-umc-bridge-cnc".to_string(), "arm-1".to_string());
        let port = start_test_server_with(
            None,
            ServerOptions {
                node_robots: table,
                ..Default::default()
            },
        );
        post(port, "/missions", r#"{"id":"m1"}"#);
        post(port, "/missions", r#"{"id":"m2"}"#);
        post(port, "/missions/m1/dispatch", r#"{"node":"arm-1"}"#);
        post(port, "/missions/m2/dispatch", r#"{"node":"arm-2"}"#);

        let (status, body) = post(port, "/nodes/hydra-umc-bridge-cnc/recover", "");
        assert_eq!(status, 200);
        assert!(body.contains("\"m1\""), "{body}");
        assert!(!body.contains("\"m2\""), "{body}");
        assert!(body.contains("\"robot\":\"arm-1\""), "{body}");
        let (_, m1_body) = get(port, "/missions/m1");
        assert!(m1_body.contains("\"Pending\""));
        let (_, m2_body) = get(port, "/missions/m2");
        assert!(!m2_body.contains("\"Pending\""), "{m2_body}");
    }

    #[test]
    fn a_node_that_is_not_in_the_table_is_its_own_robot() {
        let _guard = net_test_lock();
        let mut table = std::collections::BTreeMap::new();
        table.insert("hydra-umc-bridge-cnc".to_string(), "arm-1".to_string());
        let port = start_test_server_with(
            None,
            ServerOptions {
                node_robots: table,
                ..Default::default()
            },
        );
        post(port, "/missions", r#"{"id":"m1"}"#);
        post(port, "/missions/m1/dispatch", r#"{"node":"arm-3"}"#);
        let (status, body) = post(port, "/nodes/arm-3/recover", "");
        assert_eq!(status, 200);
        assert!(
            body.contains("\"m1\"") && body.contains("\"robot\":\"arm-3\""),
            "{body}"
        );
    }

    #[test]
    fn recover_still_succeeds_even_when_job_dispatcher_is_unreachable() {
        // Found while auditing the code: handle_recover() now also
        // notifies Job-Dispatcher to requeue
        // (job_dispatcher::requeue_job(), see that module's own tests
        // for the exact two-request contract) - but the registry above
        // is already the real source of truth for mission state
        // regardless of whether Job-Dispatcher is configured/reachable,
        // same best-effort reasoning every other job_dispatcher.rs call
        // already follows. A real unreachable port, not a mock.
        let _guard = net_test_lock();
        let (jd_url, _rx) = fake_job_dispatcher_routing(jd_assigning("node-a", false));
        let port = start_test_server_with_job_dispatcher(Some(jd_url));
        post(port, "/missions", r#"{"id":"m1"}"#);
        post(port, "/missions/m1/auto-dispatch", "");

        let (status, body) = post(port, "/nodes/node-a/recover", "");
        assert_eq!(status, 200);
        assert!(body.contains("m1"));

        let (_, m1_body) = get(port, "/missions/m1");
        assert!(m1_body.contains("\"Pending\""));
    }

    #[test]
    fn node_jobs_asks_the_dispatcher_only_for_that_robots_jobs() {
        let _guard = net_test_lock();
        let (jd_url, rx) = fake_job_dispatcher_capturing(
            200,
            r#"[{"ID":"m1","Status":"assigned","AssignedRobot":"node-a","Attempt":1}]"#,
        );
        let port = start_test_server_with_job_dispatcher(Some(jd_url));
        let (status, body) = get(port, "/nodes/node-a/jobs");
        assert_eq!(status, 200);
        assert!(body.contains("\"m1\"") && body.contains("\"node-a\""));
        let calls = drain(&rx);
        assert!(
            calls
                .iter()
                .any(|c| c.starts_with("GET /jobs?robot=node-a ")),
            "expected the filtered request, got {calls:?}"
        );
    }

    #[test]
    fn node_jobs_without_a_dispatcher_is_a_503() {
        let _guard = net_test_lock();
        let port = start_test_server();
        assert_eq!(get(port, "/nodes/node-a/jobs").0, 503);
    }

    #[test]
    fn recover_notifies_job_dispatcher_to_requeue_when_configured() {
        // Real, reachable fake this time - proves handle_recover asks for the
        // requeue naming the node that went away.
        let _guard = net_test_lock();
        let (jd_url, rx) = fake_job_dispatcher_routing(jd_assigning("node-a", true));
        let port = start_test_server_with_job_dispatcher(Some(jd_url));
        post(port, "/missions", r#"{"id":"m1"}"#);
        post(port, "/missions/m1/auto-dispatch", "");
        drain(&rx);

        let (status, body) = post(port, "/nodes/node-a/recover", "");
        assert_eq!(status, 200);
        assert!(body.contains("m1"));
        let calls = drain(&rx);
        let requeue = calls
            .iter()
            .find(|c| c.starts_with("POST /jobs/requeue"))
            .unwrap_or_else(|| panic!("expected a requeue request, got {calls:?}"));
        assert!(requeue.contains("\"id\":\"m1\""));
        assert!(requeue.contains("\"robotId\":\"node-a\""));
    }

    #[test]
    fn a_manual_dispatch_is_refused_while_a_job_dispatcher_owns_the_assignment() {
        let _guard = net_test_lock();
        let (jd_url, rx) = fake_job_dispatcher_routing(jd_holding("pending"));
        let port = start_test_server_with_job_dispatcher(Some(jd_url));
        post(port, "/missions", r#"{"id":"m1"}"#);
        drain(&rx);

        let (status, body) = post(port, "/missions/m1/dispatch", r#"{"node":"node-a"}"#);
        assert_eq!(status, 409, "{body}");
        assert!(body.contains("auto-dispatch"), "{body}");
        assert!(body.contains("job-dispatcher"), "{body}");

        // nothing moved and the job-dispatcher was not touched
        let (_, m1_body) = get(port, "/missions/m1");
        assert!(m1_body.contains("\"Pending\""), "{m1_body}");
        assert!(
            drain(&rx).is_empty(),
            "a refused manual dispatch must not call the job-dispatcher"
        );
    }

    #[test]
    fn list_and_get_missions() {
        let _guard = net_test_lock();
        let port = start_test_server();
        post(port, "/missions", r#"{"id":"m1"}"#);
        let (status, body) = get(port, "/missions");
        assert_eq!(status, 200);
        assert!(body.contains("m1"));

        let (status, _) = get(port, "/missions/does-not-exist");
        assert_eq!(status, 404);
    }

    #[test]
    fn stats_reports_mission_count() {
        let _guard = net_test_lock();
        let port = start_test_server();
        post(port, "/missions", r#"{"id":"m1"}"#);
        post(port, "/missions", r#"{"id":"m2"}"#);
        let (status, body) = get(port, "/stats");
        assert_eq!(status, 200);
        assert!(body.contains("\"missionCount\":2"));
    }

    #[test]
    fn unknown_path_is_404() {
        let _guard = net_test_lock();
        let port = start_test_server();
        let (status, _) = get(port, "/nope");
        assert_eq!(status, 404);
    }

    #[test]
    fn add_without_job_dispatcher_configured_reports_it_honestly() {
        let _guard = net_test_lock();
        let port = start_test_server(); // no job_dispatcher_url
        let (status, body) = post(port, "/missions", r#"{"id":"m1"}"#);
        assert_eq!(status, 200);
        assert!(body.contains("\"submitted\":false"));
        assert!(body.contains("no --job-dispatcher-url configured"));
    }

    #[test]
    fn add_submits_the_real_mission_to_job_dispatcher_when_configured() {
        let _guard = net_test_lock();
        let jd_url =
            fake_job_dispatcher(201, r#"{"ID":"m1","Status":"pending","result":"created"}"#);
        let port = start_test_server_with_job_dispatcher(Some(jd_url));
        let (status, body) = post(port, "/missions", r#"{"id":"m1"}"#);
        assert_eq!(status, 200);
        assert!(body.contains("\"submitted\":true"));
    }

    #[test]
    fn auto_dispatch_without_job_dispatcher_configured_is_503() {
        let _guard = net_test_lock();
        let port = start_test_server();
        post(port, "/missions", r#"{"id":"m1"}"#);
        let (status, _) = post(port, "/missions/m1/auto-dispatch", "");
        assert_eq!(status, 503);
    }

    #[test]
    fn auto_dispatch_unknown_mission_is_404() {
        let _guard = net_test_lock();
        let jd_url = fake_job_dispatcher(200, "[]");
        let port = start_test_server_with_job_dispatcher(Some(jd_url));
        let (status, _) = post(port, "/missions/does-not-exist/auto-dispatch", "");
        assert_eq!(status, 404);
    }

    #[test]
    fn auto_dispatch_transitions_the_mission_to_whatever_robot_job_dispatcher_assigned() {
        let _guard = net_test_lock();
        let jd_url = fake_job_dispatcher(200, r#"[{"JobID":"m1","RobotID":"arm-3"}]"#);
        let port = start_test_server_with_job_dispatcher(Some(jd_url));
        post(port, "/missions", r#"{"id":"m1"}"#);

        let (status, body) = post(port, "/missions/m1/auto-dispatch", "");
        assert_eq!(status, 200);
        assert!(body.contains("\"assigned\":true"));
        assert!(body.contains("arm-3"));

        let (_, m1_body) = get(port, "/missions/m1");
        assert!(m1_body.contains("Dispatched"));
        assert!(m1_body.contains("arm-3"));
    }

    #[test]
    fn auto_dispatch_reports_honestly_when_no_robot_matched_this_pass() {
        let _guard = net_test_lock();
        let jd_url = fake_job_dispatcher(200, "[]"); // real, empty dispatch pass
        let port = start_test_server_with_job_dispatcher(Some(jd_url));
        post(port, "/missions", r#"{"id":"m1"}"#);

        let (status, body) = post(port, "/missions/m1/auto-dispatch", "");
        assert_eq!(status, 200);
        assert!(body.contains("\"assigned\":false"));

        let (_, m1_body) = get(port, "/missions/m1");
        assert!(
            m1_body.contains("\"Pending\""),
            "an unmatched mission must stay Pending, not silently move on"
        );
    }

    // a single /dispatch pass can assign several missions at once -
    // only the requested one was ever reconciled locally.
    #[test]
    fn auto_dispatch_reconciles_every_real_assignment_the_pass_returned_not_only_the_requested_one()
    {
        let _guard = net_test_lock();
        let jd_url = fake_job_dispatcher(
            200,
            r#"[{"JobID":"m1","RobotID":"arm-1"},{"JobID":"m2","RobotID":"arm-2"}]"#,
        );
        let port = start_test_server_with_job_dispatcher(Some(jd_url));
        post(port, "/missions", r#"{"id":"m1"}"#);
        post(port, "/missions", r#"{"id":"m2"}"#);

        let (status, body) = post(port, "/missions/m1/auto-dispatch", "");
        assert_eq!(status, 200);
        assert!(body.contains("arm-1"));

        // m2 was never the requested mission, but the same real dispatch
        // pass reserved arm-2 for it on Job-Dispatcher's side - the local
        // registry must reflect that too, not leave it looking "Pending"
        // while its robot is genuinely already busy.
        let (_, m2_body) = get(port, "/missions/m2");
        assert!(
            m2_body.contains("Dispatched") && m2_body.contains("arm-2"),
            "m2's own real assignment from the same dispatch pass must be reconciled locally too, got: {m2_body}"
        );
    }

    // (found in the same review pass, P1): completing/cancelling a
    // mission never told Job-Dispatcher, which could keep believing the
    // job (and its robot's reservation) was still active.
    #[test]
    fn complete_confirms_the_real_terminal_outcome_to_job_dispatcher() {
        let _guard = net_test_lock();
        let (jd_url, rx) = fake_job_dispatcher_routing(jd_assigning("arm-3", true));
        let port = start_test_server_with_job_dispatcher(Some(jd_url));
        post(port, "/missions", r#"{"id":"m1"}"#);
        drain(&rx); // the /jobs/submit call from add
        post(port, "/missions/m1/auto-dispatch", "");
        drain(&rx); // the dispatch pass
        post(port, "/missions/m1/start", "");

        let (status, body) = post(port, "/missions/m1/complete", "");
        assert_eq!(status, 200);
        assert!(body.contains("\"remote_close_confirmed\":true"), "{body}");

        let calls = drain(&rx);
        assert!(calls[0].starts_with("GET /jobs/m1 "), "{calls:?}");
        let complete = &calls[1];
        assert!(complete.starts_with("POST /jobs/complete"), "{calls:?}");
        assert!(complete.contains("\"id\":\"m1\""));
        assert!(complete.contains("\"success\":true"));
        assert!(
            complete.contains("\"robotId\":\"arm-3\""),
            "the close must name the robot job-dispatcher says holds the job: {complete}"
        );
    }

    #[test]
    fn cancel_confirms_the_real_terminal_outcome_to_job_dispatcher() {
        let _guard = net_test_lock();
        let (jd_url, rx) = fake_job_dispatcher_routing(jd_holding("pending"));
        let port = start_test_server_with_job_dispatcher(Some(jd_url));
        post(port, "/missions", r#"{"id":"m1"}"#);
        drain(&rx); // the /jobs/submit call from add

        let (status, _) = post(port, "/missions/m1/cancel", "");
        assert_eq!(status, 200);

        let calls = drain(&rx);
        assert!(calls[0].starts_with("GET /jobs/m1 "), "{calls:?}");
        assert!(
            calls[1].starts_with("POST /jobs/cancel"),
            "a mission cancelled while its job is still queued must withdraw the job: {calls:?}"
        );
        assert!(calls[1].contains("\"id\":\"m1\""));
    }

    #[test]
    fn a_close_is_recorded_before_job_dispatcher_is_asked() {
        // The outbox entry and the unconfirmed flag exist even when the
        // answer never comes (here: nothing is listening), so a restart
        // finds the close still pending.
        let _guard = net_test_lock();
        let port = start_test_server_with_job_dispatcher(Some("http://127.0.0.1:1".to_string()));
        post(port, "/missions", r#"{"id":"m1"}"#);
        post(port, "/missions/m1/cancel", "");
        let outbox_path =
            std::env::temp_dir().join(format!("orchestrator-server-test-outbox-{port}.json"));
        let outbox = RemoteCloseOutbox::load(outbox_path).unwrap();
        assert_eq!(outbox.pending().len(), 1);
        let missions_path =
            std::env::temp_dir().join(format!("orchestrator-server-test-missions-{port}.json"));
        let on_disk = MissionRegistry::load(missions_path).unwrap();
        assert!(!on_disk.get("m1").unwrap().remote_close_confirmed);
    }

    #[test]
    fn a_terminal_mission_left_unconfirmed_by_a_crash_is_adopted_into_the_outbox() {
        let mut registry = MissionRegistry::new();
        {
            let m = registry.add("m1");
            m.cancel().unwrap();
            m.mark_remote_close_pending();
            registry.add("m2").cancel().unwrap(); // confirmed, must not be adopted
        }
        let registry: SharedRegistry = Arc::new(Mutex::new(registry));
        let outbox = test_outbox("adopt");
        adopt_unconfirmed_closes(&registry, &outbox);
        let pending = outbox.pending();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].mission_id, "m1");
        assert!(!pending[0].success);
    }

    #[test]
    fn cancel_does_not_re_notify_job_dispatcher_on_an_idempotent_re_cancel() {
        let _guard = net_test_lock();
        let (jd_url, rx) = fake_job_dispatcher_routing(jd_holding("pending"));
        let port = start_test_server_with_job_dispatcher(Some(jd_url));
        post(port, "/missions", r#"{"id":"m1"}"#);
        drain(&rx); // the /jobs/submit call from add

        post(port, "/missions/m1/cancel", "");
        assert!(
            !drain(&rx).is_empty(),
            "the first, real cancellation must notify job-dispatcher"
        );

        let (status, body) = post(port, "/missions/m1/cancel", "");
        assert_eq!(status, 200);
        assert!(body.contains("AlreadyCancelled"));
        assert!(
            drain(&rx).is_empty(),
            "a no-op re-cancel of an already-cancelled mission must not notify job-dispatcher again"
        );
    }

    // a failed confirmation to Job-Dispatcher has to stay visible to the
    // caller - the mission must not look identical to a confirmed one.
    #[test]
    fn complete_marks_remote_close_pending_when_job_dispatcher_call_fails() {
        let _guard = net_test_lock();
        let (jd_url, _rx) = fake_job_dispatcher_routing(jd_assigning("node-a", false));
        let port = start_test_server_with_job_dispatcher(Some(jd_url));
        post(port, "/missions", r#"{"id":"m1"}"#);
        post(port, "/missions/m1/auto-dispatch", "");
        post(port, "/missions/m1/start", "");

        let (status, body) = post(port, "/missions/m1/complete", "");
        assert_eq!(status, 200);
        assert!(
            body.contains("\"remote_close_confirmed\":false"),
            "a failed job-dispatcher confirmation must be reflected honestly, got: {body}"
        );

        // GET must show the same real, current fact - not a stale
        // snapshot from before the failed confirmation attempt.
        let (_, get_body) = get(port, "/missions/m1");
        assert!(get_body.contains("\"remote_close_confirmed\":false"));
    }

    #[test]
    fn cancel_marks_remote_close_pending_when_job_dispatcher_call_fails() {
        let _guard = net_test_lock();
        let port = start_test_server_with_job_dispatcher(Some("http://127.0.0.1:1".to_string()));
        post(port, "/missions", r#"{"id":"m1"}"#);

        let (status, body) = post(port, "/missions/m1/cancel", "");
        assert_eq!(status, 200);
        assert!(body.contains("\"remote_close_confirmed\":false"));
    }

    /// A real, unique-per-test RemoteCloseOutbox backed by a real temp
    /// file - never shared between tests (which run concurrently), same
    /// reasoning as `start_test_server_with_job_dispatcher`'s own outbox
    /// path above.
    fn test_outbox(name: &str) -> RemoteCloseOutbox {
        let path = std::env::temp_dir().join(format!(
            "orchestrator-reconcile-test-outbox-{}-{name}.json",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path); // start clean even if a previous run left one behind
        RemoteCloseOutbox::load(path).expect("a fresh test outbox path must always load cleanly")
    }

    // these
    // three tests now exercise reconcile_pending_remote_closes()'s real
    // worklist source - the durable RemoteCloseOutbox, not
    // MissionRegistry's own in-memory pending_remote_closes() - proving
    // it retries correctly even when (as after a real restart)
    // MissionRegistry has never heard of the mission at all.

    #[test]
    fn reconcile_pending_remote_closes_confirms_a_previously_failed_completion() {
        // Direct unit test of the real background-retry logic, without
        // waiting on REMOTE_CLOSE_RETRY_INTERVAL's own real 30s cadence -
        // exercises the exact same function run()'s own background
        // thread calls, against a real (fast, in-test) fake
        // Job-Dispatcher.
        let registry: SharedRegistry = Arc::new(Mutex::new(MissionRegistry::new()));
        {
            let mut reg = registry.lock().unwrap();
            let mission = reg.add("m1");
            mission.dispatch("node-a").unwrap();
            mission.start().unwrap();
            mission.complete().unwrap();
            mission.mark_remote_close_pending(); // simulates the earlier failed attempt
        }
        let outbox = test_outbox("confirms-previously-failed");
        outbox.mark_pending("m1", true); // the real, durable record handle_complete would also have written

        let (jd_url, rx) = fake_job_dispatcher_routing(jd_holding("assigned"));
        reconcile_pending_remote_closes(&registry, &outbox, &jd_url);

        let calls = drain(&rx);
        let request = calls
            .iter()
            .find(|c| c.starts_with("POST /jobs/complete"))
            .expect("expected a real retried /jobs/complete call");
        assert!(request.contains("\"id\":\"m1\""));
        assert!(request.contains("\"success\":true"));

        let reg = registry.lock().unwrap();
        assert!(
            reg.get("m1").unwrap().remote_close_confirmed,
            "a successful retry must clear the pending flag"
        );
        assert!(
            outbox.pending().is_empty(),
            "a successful retry must also clear the real, durable outbox entry"
        );
    }

    #[test]
    fn reconcile_pending_remote_closes_leaves_the_flag_pending_when_the_retry_also_fails() {
        let registry: SharedRegistry = Arc::new(Mutex::new(MissionRegistry::new()));
        {
            let mut reg = registry.lock().unwrap();
            let mission = reg.add("m1");
            mission.dispatch("node-a").unwrap();
            mission.start().unwrap();
            mission.complete().unwrap();
            mission.mark_remote_close_pending();
        }
        let outbox = test_outbox("leaves-pending-on-retry-failure");
        outbox.mark_pending("m1", true);

        reconcile_pending_remote_closes(&registry, &outbox, "http://127.0.0.1:1"); // real unreachable port

        let reg = registry.lock().unwrap();
        assert!(
            !reg.get("m1").unwrap().remote_close_confirmed,
            "a retry that also fails must leave the mission pending, not silently mark it confirmed"
        );
        assert_eq!(
            outbox.pending().len(),
            1,
            "a retry that also fails must leave the real, durable outbox entry in place"
        );
    }

    #[test]
    fn reconcile_pending_remote_closes_ignores_missions_that_never_needed_one() {
        let registry: SharedRegistry = Arc::new(Mutex::new(MissionRegistry::new()));
        {
            let mut reg = registry.lock().unwrap();
            reg.add("m1"); // still Pending - not terminal at all, nothing to reconcile
        }
        let outbox = test_outbox("ignores-never-needed-one"); // real, but genuinely empty
        let (jd_url, rx) = fake_job_dispatcher_capturing(200, "{}");
        reconcile_pending_remote_closes(&registry, &outbox, &jd_url);
        assert!(
            rx.recv_timeout(std::time::Duration::from_millis(200))
                .is_err(),
            "an empty outbox has nothing to reconcile and must never be called out to"
        );
    }

    #[test]
    fn reconcile_pending_remote_closes_recovers_a_mission_a_real_restart_has_forgotten() {
        // The real point of a fresh MissionRegistry (exactly
        // what a real process restart produces - see mission.rs's own
        // module doc) has NEVER heard of "m1" at all, yet the durable
        // outbox alone is still enough to retry confirming its closure
        // to Job-Dispatcher - no orphaned reservation left behind purely
        // because this process forgot the mission ever existed.
        let registry: SharedRegistry = Arc::new(Mutex::new(MissionRegistry::new()));
        let outbox = test_outbox("recovers-after-restart");
        outbox.mark_pending("m1", true); // simulates outbox.load() at startup finding a real leftover entry

        let (jd_url, rx) = fake_job_dispatcher_routing(jd_holding("assigned"));
        reconcile_pending_remote_closes(&registry, &outbox, &jd_url);

        let calls = drain(&rx);
        let request = calls
            .iter()
            .find(|c| c.starts_with("POST /jobs/complete"))
            .expect("expected a real retried /jobs/complete call even with no matching mission in the registry");
        assert!(request.contains("\"id\":\"m1\""));
        assert!(request.contains("\"success\":true"));

        assert!(
            outbox.pending().is_empty(),
            "a successful retry must clear the outbox entry even when MissionRegistry never knew this mission"
        );
        assert!(
            registry.lock().unwrap().get("m1").is_none(),
            "this test's whole point: the registry genuinely never knew about m1"
        );
    }

    #[test]
    fn loopback_addresses_are_recognised_and_nothing_else_is() {
        for addr in [
            "127.0.0.1",
            "localhost",
            "LOCALHOST",
            "::1",
            "[::1]",
            "127.0.0.5",
            "127.0.0.1:8114",
            "localhost:8114",
            "[::1]:8114",
        ] {
            assert!(is_loopback_addr(addr), "{addr} is loopback");
        }
        for addr in [
            "0.0.0.0",
            "192.168.0.180",
            "::",
            "example.com",
            "",
            "0.0.0.0:8114",
            "192.168.0.180:8114",
            "[::]:8114",
            "example.com:8114",
        ] {
            assert!(!is_loopback_addr(addr), "{addr} is not loopback");
        }
    }

    #[test]
    fn the_process_refuses_to_serve_the_network_without_a_token() {
        assert!(startup_problem("127.0.0.1", None, false).is_none());
        // main.rs hands over "host:port", exactly as it binds
        assert!(startup_problem("127.0.0.1:8114", None, false).is_none());
        assert!(startup_problem("0.0.0.0:8114", None, false).is_some());
        assert!(startup_problem("0.0.0.0", None, false).is_some());
        assert!(startup_problem("192.168.0.180", Some(""), false).is_some());
        assert!(startup_problem("0.0.0.0", Some("a-token"), false).is_none());
        assert!(startup_problem("0.0.0.0", None, true).is_none());
    }

    #[test]
    fn with_a_token_every_route_but_health_demands_it() {
        let _guard = net_test_lock();
        let port = start_test_server_with(
            None,
            ServerOptions {
                token: Some("s3cret-token".to_string()),
                require_attempt: false,
                keep_finished: 0,
                takeover: false,
                ..Default::default()
            },
        );
        for (method, path) in [
            ("GET", "/missions"),
            ("GET", "/stats"),
            ("POST", "/missions"),
            ("POST", "/nodes/node-a/recover"),
            ("POST", "/missions/m1/complete"),
        ] {
            let (status, _) = request(port, method, path, "{}");
            assert_eq!(status, 401, "{method} {path} without a token");
            let (status, _) = request_with_auth(port, method, path, "{}", Some("wrong-token"));
            assert_eq!(status, 401, "{method} {path} with a wrong token");
        }
        let (status, body) = get(port, "/health");
        assert_eq!(status, 200, "liveness stays open");
        assert!(body.contains("HYDRA-UMC-ORCHESTRATOR"));
        let (status, _) = request_with_auth(port, "GET", "/missions", "", Some("s3cret-token"));
        assert_eq!(status, 200);
    }

    /// A token of HYDRA-UMC-SERVER signed with `key`, valid for ten minutes.
    fn server_token(key: &[u8], role: &str) -> String {
        fn b64(data: &[u8]) -> String {
            const TABLE: &[u8; 64] =
                b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
            let mut out = String::new();
            for chunk in data.chunks(3) {
                let n = chunk
                    .iter()
                    .enumerate()
                    .fold(0u32, |acc, (i, b)| acc | (u32::from(*b) << (16 - 8 * i)));
                for i in 0..=chunk.len() {
                    out.push(TABLE[((n >> (18 - 6 * i)) & 63) as usize] as char);
                }
            }
            out
        }
        let head = b64(br#"{"alg":"HS256","typ":"JWT"}"#);
        let exp = crate::logging::now_ms() / 1000 + 600;
        let body = b64(format!(r#"{{"username":"ana","role":"{role}","exp":{exp}}}"#).as_bytes());
        let mac = crate::hmac::hmac_sha256(key, format!("{head}.{body}").as_bytes());
        format!("{head}.{body}.{}", b64(&mac))
    }

    #[test]
    fn with_the_identity_of_the_server_nothing_is_open_and_a_viewer_only_reads() {
        let _guard = net_test_lock();
        let key = b"0123456789abcdef0123456789abcdef".to_vec();
        let port = start_test_server_with(
            None,
            ServerOptions {
                identity_key: Some(key.clone()),
                ..Default::default()
            },
        );
        for path in ["/missions", "/stats", "/health"] {
            assert_eq!(get(port, path).0, 401, "GET {path} without a credential");
            let (status, _) = request_with_auth(port, "GET", path, "", Some("not-a-token"));
            assert_eq!(status, 401, "GET {path} with a bad token");
            let viewer = server_token(&key, "viewer");
            let (status, _) = request_with_auth(port, "GET", path, "", Some(viewer.as_str()));
            assert_eq!(status, 200, "GET {path} as a viewer");
        }
        let viewer = server_token(&key, "viewer");
        let (status, _) = request_with_auth(port, "POST", "/missions", "{}", Some(viewer.as_str()));
        assert_eq!(status, 401, "a viewer does not change anything");
        let (status, _) = request_with_auth(port, "POST", "/estop", "{}", Some(viewer.as_str()));
        assert_eq!(status, 403, "a viewer does not stop the fleet");
        let operator = server_token(&key, "operator");
        let (status, _) =
            request_with_auth(port, "POST", "/missions", "{}", Some(operator.as_str()));
        assert_ne!(status, 401, "an operator is let in");
        let forged = server_token(b"another-key-of-more-than-32-characters!", "admin");
        let (status, _) = request_with_auth(port, "GET", "/missions", "", Some(forged.as_str()));
        assert_eq!(status, 401, "a token signed with another key");
    }

    #[test]
    fn with_the_identity_of_the_server_the_token_of_the_api_keeps_working() {
        let _guard = net_test_lock();
        let port = start_test_server_with(
            None,
            ServerOptions {
                token: Some("s3cret-token".to_string()),
                identity_key: Some(b"0123456789abcdef0123456789abcdef".to_vec()),
                ..Default::default()
            },
        );
        let (status, _) = request_with_auth(port, "GET", "/missions", "", Some("s3cret-token"));
        assert_eq!(status, 200);
        assert_eq!(get(port, "/health").0, 401);
    }

    #[test]
    fn without_a_token_nothing_changes_for_a_loopback_deployment() {
        let _guard = net_test_lock();
        let port = start_test_server();
        assert_eq!(get(port, "/missions").0, 200);
        assert_eq!(get(port, "/health").0, 200);
    }

    fn metrics_on() -> ServerOptions {
        ServerOptions {
            metrics: true,
            ..ServerOptions::default()
        }
    }

    #[test]
    fn the_metrics_are_off_by_default_and_answer_like_an_unknown_route() {
        let _guard = net_test_lock();
        let port = start_test_server();
        assert_eq!(get(port, "/metrics").0, 404);
        let guarded = start_test_server_with(
            None,
            ServerOptions {
                token: Some("s3cret-token".to_string()),
                ..Default::default()
            },
        );
        let (status, _) = request_with_auth(guarded, "GET", "/metrics", "", Some("s3cret-token"));
        assert_eq!(status, 404, "closed means closed, even with the token");
    }

    #[test]
    fn the_metrics_are_prometheus_text_with_numbers_only() {
        let _guard = net_test_lock();
        let port = start_test_server_with(None, metrics_on());
        post(port, "/missions", r#"{"id":"secret-mission-name"}"#);
        get(port, "/missions/unknown");
        let (status, text) = get(port, "/metrics");
        assert_eq!(status, 200, "{text}");
        assert!(text.contains("# TYPE hydra_umc_service_info gauge"));
        assert!(
            text.contains("hydra_umc_service_info{service=\"hydra-umc-orchestrator\",version=\"")
        );
        assert!(text.contains("hydra_umc_service_health{service=\"hydra-umc-orchestrator\"} 1"));
        assert!(text.contains("check=\"registry\"} 1"));
        assert!(text.contains("class=\"4xx\"}"));
        assert!(!text.contains("secret-mission-name"));
        assert!(!text.contains("/missions"));
    }

    #[test]
    fn the_metrics_ask_for_the_token_when_one_is_set() {
        let _guard = net_test_lock();
        let port = start_test_server_with(
            None,
            ServerOptions {
                token: Some("s3cret-token".to_string()),
                metrics: true,
                ..Default::default()
            },
        );
        assert_eq!(get(port, "/metrics").0, 401);
        let (status, _) = request_with_auth(port, "GET", "/metrics", "", Some("wrong-token"));
        assert_eq!(status, 401);
        let (status, text) = request_with_auth(port, "GET", "/metrics", "", Some("s3cret-token"));
        assert_eq!(status, 200);
        assert!(!text.contains("s3cret-token"));
    }

    #[test]
    fn a_body_over_the_limit_is_413_and_the_server_keeps_serving() {
        let _guard = net_test_lock();
        let port = start_test_server();
        let big = format!(
            "{{\"id\":\"{}\"}}",
            "x".repeat(MAX_BODY_BYTES as usize + 1024)
        );
        assert_eq!(post(port, "/missions", &big).0, 413);
        assert_eq!(post(port, "/missions/m1/complete", &big).0, 413);
        assert_eq!(post(port, "/missions/m1/fail", &big).0, 413);
        assert_eq!(post(port, "/missions", r#"{"id":"m1"}"#).0, 200);
    }

    #[test]
    fn a_late_report_from_the_node_that_lost_the_mission_is_refused_over_http() {
        let _guard = net_test_lock();
        let port = start_test_server();
        post(port, "/missions", r#"{"id":"m1"}"#);
        post(port, "/missions/m1/dispatch", r#"{"node":"node-a"}"#);
        post(
            port,
            "/missions/m1/start",
            r#"{"attempt":1,"node":"node-a"}"#,
        );

        // node-a is declared unavailable, the mission goes to node-b
        post(port, "/nodes/node-a/recover", "");
        let (status, body) = post(port, "/missions/m1/dispatch", r#"{"node":"node-b"}"#);
        assert_eq!(status, 200, "{body}");
        assert!(body.contains("\"attempt\":3"), "{body}");

        // node-a comes back from the partition and reports what it believes
        for path in ["/missions/m1/start", "/missions/m1/complete"] {
            let (status, body) = post(port, path, r#"{"attempt":1,"node":"node-a"}"#);
            assert_eq!(status, 409, "{path}: {body}");
            assert!(body.contains("stale"), "{path}: {body}");
        }
        let (status, _) = post(port, "/missions/m1/fail", r#"{"reason":"x","attempt":1}"#);
        assert_eq!(status, 409, "a stale node must not fail the mission either");

        // the mission is untouched, and node-b can carry on
        let (_, m) = get(port, "/missions/m1");
        assert!(m.contains("node-b") && m.contains("Dispatched"), "{m}");
        assert_eq!(
            post(
                port,
                "/missions/m1/start",
                r#"{"attempt":3,"node":"node-b"}"#
            )
            .0,
            200
        );
        assert_eq!(
            post(port, "/missions/m1/complete", r#"{"attempt":3}"#).0,
            200
        );
    }

    #[test]
    fn requests_without_fencing_fields_still_work_unless_the_attempt_is_required() {
        let _guard = net_test_lock();
        let port = start_test_server();
        post(port, "/missions", r#"{"id":"m1"}"#);
        post(port, "/missions/m1/dispatch", r#"{"node":"node-a"}"#);
        assert_eq!(post(port, "/missions/m1/start", "").0, 200);
        assert_eq!(post(port, "/missions/m1/complete", "").0, 200);

        let strict = start_test_server_with(
            None,
            ServerOptions {
                token: None,
                require_attempt: true,
                keep_finished: 0,
                takeover: false,
                ..Default::default()
            },
        );
        post(strict, "/missions", r#"{"id":"m2"}"#);
        post(strict, "/missions/m2/dispatch", r#"{"node":"node-a"}"#);
        let (status, body) = post(strict, "/missions/m2/start", "");
        assert_eq!(status, 400, "{body}");
        assert!(body.contains("attempt"));
        assert_eq!(
            post(strict, "/missions/m2/start", r#"{"attempt":1}"#).0,
            200
        );
        assert_eq!(
            post(strict, "/missions/m2/complete", r#"{"attempt":1}"#).0,
            200
        );
    }

    #[test]
    fn a_malformed_fencing_body_is_400() {
        let _guard = net_test_lock();
        let port = start_test_server();
        post(port, "/missions", r#"{"id":"m1"}"#);
        post(port, "/missions/m1/dispatch", r#"{"node":"node-a"}"#);
        assert_eq!(post(port, "/missions/m1/start", "not json").0, 400);
        assert_eq!(
            post(port, "/missions/m1/start", r#"{"attempt":"one"}"#).0,
            400
        );
    }
    #[test]
    fn a_node_name_with_escapes_is_decoded_before_it_is_matched() {
        let _guard = net_test_lock();
        let port = start_test_server();
        post(port, "/missions", r#"{"id":"m1"}"#);
        post(port, "/missions/m1/dispatch", r#"{"node":"cell a/1"}"#);
        let (status, body) = post(port, "/nodes/cell%20a%2F1/recover", "");
        assert_eq!(status, 200);
        assert!(body.contains("m1"), "{body}");
    }

    #[test]
    fn mission_ids_are_validated_and_a_finished_mission_is_not_reopened() {
        let _guard = net_test_lock();
        let (jd_url, rx) = fake_job_dispatcher_routing(jd_holding("pending"));
        let port = start_test_server_with_job_dispatcher(Some(jd_url));
        for bad in [r#"{"id":""}"#, r#"{"id":"a/b"}"#, r#"{"id":"a b"}"#] {
            assert_eq!(post(port, "/missions", bad).0, 400, "{bad}");
        }
        assert!(
            drain(&rx).is_empty(),
            "an invalid id must never reach job-dispatcher"
        );

        post(port, "/missions", r#"{"id":"m1"}"#);
        post(port, "/missions/m1/cancel", "");
        drain(&rx);
        let (status, body) = post(port, "/missions", r#"{"id":"m1"}"#);
        assert_eq!(status, 409, "{body}");
        assert!(
            drain(&rx).is_empty(),
            "a finished mission must not be submitted again: job-dispatcher would run it"
        );
        let (_, m) = get(port, "/missions/m1");
        assert!(m.contains("Cancelled"));
    }

    #[test]
    fn the_routing_hints_of_a_mission_reach_job_dispatcher() {
        let _guard = net_test_lock();
        let (jd_url, rx) = fake_job_dispatcher_routing(jd_holding("pending"));
        let port = start_test_server_with_job_dispatcher(Some(jd_url));
        let (status, body) = post(
            port,
            "/missions",
            r#"{"id":"m1","priority":9,"requiredTool":"Laser","location":"cell-2","dependsOn":["prep"]}"#,
        );
        assert_eq!(status, 200);
        assert!(body.contains("Laser"), "{body}");
        let calls = drain(&rx);
        let submit = calls
            .iter()
            .find(|c| c.starts_with("POST /jobs/submit"))
            .unwrap();
        assert!(submit.contains("\"priority\":9"));
        assert!(submit.contains("\"requiredTool\":\"Laser\""));
        assert!(submit.contains("\"location\":\"cell-2\""));
        assert!(submit.contains("\"dependsOn\":[\"prep\"]"));
    }

    #[test]
    fn auto_dispatch_submits_a_pending_mission_whose_first_submission_was_lost() {
        let _guard = net_test_lock();
        let (jd_url, rx) = fake_job_dispatcher_routing(|req| {
            if req.starts_with("POST /dispatch") {
                (200, r#"[{"JobID":"m1","RobotID":"arm-3"}]"#)
            } else {
                (201, r#"{"ID":"m1","Status":"pending"}"#)
            }
        });
        let port = start_test_server_with_job_dispatcher(Some(jd_url));
        post(port, "/missions", r#"{"id":"m1"}"#);
        drain(&rx);
        let (status, body) = post(port, "/missions/m1/auto-dispatch", "");
        assert_eq!(status, 200, "{body}");
        let calls = drain(&rx);
        assert!(calls[0].starts_with("POST /jobs/submit"), "{calls:?}");
        assert!(calls[1].starts_with("POST /dispatch"), "{calls:?}");
    }

    #[test]
    fn work_assigned_for_a_mission_that_is_already_closed_is_handed_back() {
        let _guard = net_test_lock();
        // job-dispatcher still had m1 queued when it was cancelled here, and
        // a dispatch pass for another mission hands it to arm-3
        let (jd_url, rx) = fake_job_dispatcher_routing(|req| {
            if req.starts_with("POST /dispatch") {
                (
                    200,
                    r#"[{"JobID":"m1","RobotID":"arm-3"},{"JobID":"m2","RobotID":"arm-4"}]"#,
                )
            } else if req.starts_with("GET /jobs/m1 ") {
                (
                    200,
                    r#"{"ID":"m1","Status":"assigned","AssignedRobot":"arm-3"}"#,
                )
            } else {
                (200, r#"{"ID":"x","Status":"pending"}"#)
            }
        });
        let port = start_test_server_with_job_dispatcher(Some(jd_url));
        post(port, "/missions", r#"{"id":"m1"}"#);
        post(port, "/missions", r#"{"id":"m2"}"#);
        post(port, "/missions/m1/cancel", "");
        drain(&rx);

        let (status, _) = post(port, "/missions/m2/auto-dispatch", "");
        assert_eq!(status, 200);
        let calls = drain(&rx);
        let release = calls
            .iter()
            .find(|c| c.starts_with("POST /jobs/complete"))
            .unwrap_or_else(|| panic!("the robot must be freed: {calls:?}"));
        assert!(release.contains("\"id\":\"m1\""));
        assert!(release.contains("\"success\":false"));
        assert!(release.contains("\"robotId\":\"arm-3\""));
        let (_, m1) = get(port, "/missions/m1");
        assert!(
            m1.contains("Cancelled"),
            "the mission stays cancelled: {m1}"
        );
    }

    #[test]
    fn stats_report_dispatcher_health_and_the_age_of_the_oldest_close() {
        let _guard = net_test_lock();
        let port = start_test_server();
        let (status, body) = get(port, "/stats");
        assert_eq!(status, 200);
        let stats: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert!(stats["oldestPendingCloseAgeSeconds"].is_null(), "{body}");
        assert!(stats["jobDispatcher"].is_object(), "{body}");
        assert!(stats["jobDispatcher"].get("lastError").is_some(), "{body}");
        assert!(stats["jobDispatcher"].get("lastOkAtMs").is_some(), "{body}");
    }

    #[test]
    fn missions_can_be_listed_by_state_and_counted() {
        let _guard = net_test_lock();
        let port = start_test_server();
        post(port, "/missions", r#"{"id":"a"}"#);
        post(port, "/missions", r#"{"id":"b"}"#);
        post(port, "/missions/b/cancel", "");
        let (_, pending) = get(port, "/missions?state=pending");
        assert!(
            pending.contains("\"a\"") && !pending.contains("\"b\""),
            "{pending}"
        );
        let (_, cancelled) = get(port, "/missions?state=Cancelled");
        assert!(cancelled.contains("\"b\"") && !cancelled.contains("\"a\""));
        let (_, page) = get(port, "/missions?limit=1&offset=1");
        assert!(page.contains("\"b\"") && !page.contains("\"a\""), "{page}");
        let (_, stats) = get(port, "/stats");
        assert!(stats.contains("\"missionCount\":2"), "{stats}");
        assert!(stats.contains("\"Cancelled\":1"), "{stats}");
        assert!(stats.contains("\"pendingRemoteCloses\":0"), "{stats}");
    }

    #[test]
    fn a_slow_upload_does_not_stop_the_other_requests() {
        let _guard = net_test_lock();
        let port = start_test_server();
        // announces 60000 bytes, sends one, and keeps the connection open
        let mut slow = TcpStream::connect(("127.0.0.1", port)).unwrap();
        slow.write_all(
            b"POST /missions HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: 60000\r\n\r\n{",
        )
        .unwrap();
        thread::sleep(std::time::Duration::from_millis(200));
        let started = std::time::Instant::now();
        assert_eq!(get(port, "/health").0, 200);
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
        drop(slow);
    }

    fn send_raw(port: u16, request: &str) -> TcpStream {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        stream
            .set_read_timeout(Some(std::time::Duration::from_secs(3)))
            .unwrap();
        stream.write_all(request.as_bytes()).unwrap();
        stream
    }

    #[test]
    fn a_huge_announced_length_does_not_bring_the_node_down() {
        let _guard = net_test_lock();
        let port = start_test_server();
        for length in ["18446744073709551615", "100000000000000"] {
            for _ in 0..WORKER_THREADS + 1 {
                let mut stream = send_raw(
                    port,
                    &format!(
                        "GET /health HTTP/1.1\r\nHost: localhost\r\nContent-Length: {length}\r\n\r\n"
                    ),
                );
                let _ = stream.read(&mut [0u8; 512]);
            }
        }
        assert_eq!(get(port, "/health").0, 200);
    }

    #[test]
    fn uploads_that_never_end_do_not_hold_up_the_stop() {
        let _guard = net_test_lock();
        let port = start_test_server();
        let _slow: Vec<TcpStream> = (0..WORKER_THREADS * 2)
            .map(|_| {
                send_raw(
                    port,
                    "POST /missions HTTP/1.1\r\nHost: localhost\r\nContent-Length: 60000\r\n\r\n{",
                )
            })
            .collect();
        thread::sleep(std::time::Duration::from_millis(300));
        let started = std::time::Instant::now();
        let (status, body) = post(port, "/estop", r#"{"by":"test"}"#);
        assert_eq!(status, 200, "{body}");
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
    }

    #[test]
    fn a_stop_engages_without_waiting_for_its_body() {
        let _guard = net_test_lock();
        let port = start_test_server();
        let mut stream = send_raw(
            port,
            "POST /estop HTTP/1.1\r\nHost: localhost\r\nContent-Length: 2000\r\n\r\n",
        );
        let mut buf = [0u8; 512];
        let n = stream.read(&mut buf).unwrap_or(0);
        let raw = String::from_utf8_lossy(&buf[..n]).to_string();
        assert!(raw.starts_with("HTTP/1.1 200"), "{raw}");
        assert!(get(port, "/estop").1.contains("\"engaged\":true"));
    }

    #[test]
    fn a_body_that_announces_more_than_the_limit_is_refused_without_reading_it() {
        let _guard = net_test_lock();
        let port = start_test_server();
        let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        stream
            .set_read_timeout(Some(std::time::Duration::from_secs(3)))
            .unwrap();
        stream
            .write_all(
                b"POST /missions HTTP/1.1\r\nHost: localhost\r\nContent-Length: 5000000\r\nConnection: close\r\n\r\n",
            )
            .unwrap();
        // the node answers at once but keeps the connection open while it
        // waits for the body it refused: one read is enough
        let mut buf = [0u8; 512];
        let n = stream.read(&mut buf).unwrap_or(0);
        let raw = String::from_utf8_lossy(&buf[..n]).to_string();
        assert!(raw.starts_with("HTTP/1.1 413"), "{raw}");
    }

    #[test]
    fn a_job_dispatcher_that_never_answers_does_not_freeze_the_api() {
        let _guard = net_test_lock();
        // accepts connections and never replies
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let jd_port = listener.local_addr().unwrap().port();
        thread::spawn(move || {
            let mut held = Vec::new();
            for stream in listener.incoming().flatten() {
                held.push(stream);
            }
        });
        let port =
            start_test_server_with_job_dispatcher(Some(format!("http://127.0.0.1:{jd_port}")));
        let blocked = thread::spawn(move || post(port, "/missions", r#"{"id":"m1"}"#));
        thread::sleep(std::time::Duration::from_millis(300));
        let started = std::time::Instant::now();
        assert_eq!(get(port, "/health").0, 200);
        assert!(started.elapsed() < std::time::Duration::from_secs(1));
        let (status, body) = blocked.join().unwrap();
        assert_eq!(
            status, 200,
            "the mission exists whatever job-dispatcher does"
        );
        assert!(body.contains("\"submitted\":false"), "{body}");
    }

    #[test]
    fn a_close_that_keeps_failing_is_retried_less_and_less_often() {
        let mut schedule = RetrySchedule::default();
        let t0 = Instant::now();
        assert!(schedule.is_due("m1", t0));
        schedule.failed("m1", t0);
        assert!(!schedule.is_due("m1", t0 + Duration::from_secs(10)));
        assert!(schedule.is_due("m1", t0 + Duration::from_secs(61)));
        // many failures: capped
        for _ in 0..20 {
            schedule.failed("m1", t0);
        }
        assert!(!schedule.is_due("m1", t0 + REMOTE_CLOSE_MAX_BACKOFF - Duration::from_secs(1)));
        assert!(schedule.is_due("m1", t0 + REMOTE_CLOSE_MAX_BACKOFF));
        schedule.succeeded("m1");
        assert!(schedule.is_due("m1", t0));
    }

    /// Contract test against the real Job-Dispatcher binary. Skipped unless
    /// `HYDRA_UMC_JOB_DISPATCHER_BIN` names a built `hydra-umc-job-dispatcher`;
    /// with it, the whole chain runs: add -> auto-dispatch -> start ->
    /// complete / cancel / recover, checked on the dispatcher's own state.
    #[test]
    fn the_chain_works_against_the_real_job_dispatcher() {
        let Ok(bin) = std::env::var("HYDRA_UMC_JOB_DISPATCHER_BIN") else {
            eprintln!("skipped: HYDRA_UMC_JOB_DISPATCHER_BIN is not set");
            return;
        };
        let _guard = net_test_lock();
        let jd_port = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap().port()
        };
        struct Kill(std::process::Child);
        impl Drop for Kill {
            fn drop(&mut self) {
                let _ = self.0.kill();
            }
        }
        let _jd = Kill(
            std::process::Command::new(bin)
                .args([
                    "-addr",
                    &format!("127.0.0.1:{jd_port}"),
                    "-robot-timeout",
                    "0",
                ])
                .stdout(std::process::Stdio::null())
                .spawn()
                .expect("the dispatcher binary must start"),
        );
        let jd = format!("http://127.0.0.1:{jd_port}");
        for _ in 0..50 {
            if TcpStream::connect(("127.0.0.1", jd_port)).is_ok() {
                break;
            }
            thread::sleep(std::time::Duration::from_millis(100));
        }
        let jd_post = |path: &str, body: &str| {
            let (status, text) = request(jd_port, "POST", path, body);
            assert!(status < 300, "{path}: {status} {text}");
        };
        jd_post("/robots", r#"{"id":"arm-1","available":true}"#);
        jd_post("/robots", r#"{"id":"arm-2","available":true}"#);

        let port = start_test_server_with_job_dispatcher(Some(jd.clone()));
        let job_status = |id: &str| get_url(jd_port, &format!("/jobs/{id}"));
        // 1. the whole happy path frees the robot
        post(port, "/missions", r#"{"id":"m1"}"#);
        post(port, "/missions/m1/auto-dispatch", "");
        post(port, "/missions/m1/start", "");
        let (_, done) = post(port, "/missions/m1/complete", "");
        assert!(done.contains("\"remote_close_confirmed\":true"), "{done}");
        assert!(
            job_status("m1").contains("\"done\""),
            "{}",
            job_status("m1")
        );
        let robots = get_url(jd_port, "/robots");
        assert!(!robots.contains("\"Available\":false"), "{robots}");

        // 2. cancelling a queued mission withdraws its job
        post(port, "/missions", r#"{"id":"m2"}"#);
        post(port, "/missions/m2/cancel", "");
        assert!(
            job_status("m2").contains("cancelled"),
            "{}",
            job_status("m2")
        );

        // 3. a node declared down gets its job back in the queue, and the robot is held
        post(port, "/missions", r#"{"id":"m3"}"#);
        post(port, "/missions/m3/auto-dispatch", "");
        let (_, m3) = get(port, "/missions/m3");
        let node = if m3.contains("arm-1") {
            "arm-1"
        } else {
            "arm-2"
        };
        let (status, body) = post(port, &format!("/nodes/{node}/recover"), "");
        assert_eq!(status, 200, "{body}");
        assert!(
            job_status("m3").contains("\"pending\""),
            "{}",
            job_status("m3")
        );
        let (_, assigned) = post(port, "/missions/m3/auto-dispatch", "");
        assert!(
            assigned.contains("\"assigned\":true") && !assigned.contains(node),
            "the job must go to the other robot: {assigned}"
        );
    }

    fn get_url(port: u16, path: &str) -> String {
        request(port, "GET", path, "").1
    }

    // ---- multi-stage plans (plan.rs) ----

    const PLAN: &str = r#"{"id":"board-7","stages":[
        {"id":"mill","priority":2,"requiredTool":"Spindle"},
        {"id":"drill","dependsOn":["mill"]},
        {"id":"inspect","dependsOn":["drill"]}]}"#;

    fn json_of(body: &str) -> serde_json::Value {
        serde_json::from_str(body).unwrap()
    }

    #[test]
    fn a_plan_becomes_one_mission_per_stage_and_posting_it_again_changes_nothing() {
        let port = start_test_server();
        let (status, body) = post(port, "/plans", PLAN);
        assert_eq!(status, 200, "{body}");
        let first = json_of(&body);
        assert_eq!(first["plan"]["status"], "pending");
        assert_eq!(first["plan"]["stages"].as_array().unwrap().len(), 3);
        let (_, mission) = get(port, "/missions/board-7.drill");
        let mission = json_of(&mission);
        assert_eq!(mission["spec"]["dependsOn"][0], "board-7.mill");
        assert_eq!(mission["plan"], "board-7");
        let (_, mill) = get(port, "/missions/board-7.mill");
        assert_eq!(json_of(&mill)["spec"]["priority"], 2);
        assert_eq!(post(port, "/plans", PLAN).0, 200);
        let (_, list) = get(port, "/missions");
        assert_eq!(json_of(&list)["missions"].as_array().unwrap().len(), 3);
        let (_, plans) = get(port, "/plans");
        assert_eq!(json_of(&plans)["plans"][0]["plan"], "board-7");
        assert_eq!(get(port, "/plans/ghost").0, 404);
    }

    #[test]
    fn a_bad_plan_is_a_400_and_creates_nothing() {
        let port = start_test_server();
        let cycle =
            r#"{"id":"p","stages":[{"id":"a","dependsOn":["b"]},{"id":"b","dependsOn":["a"]}]}"#;
        let (status, body) = post(port, "/plans", cycle);
        assert_eq!(status, 400);
        assert!(body.contains("cycle"), "{body}");
        assert_eq!(post(port, "/plans", "not json").0, 400);
        assert_eq!(post(port, "/plans", r#"{"id":"p","stages":[]}"#).0, 400);
        assert_eq!(
            post(
                port,
                "/plans",
                r#"{"id":"p","stages":[{"id":"a","dependsOn":["x"]}]}"#
            )
            .0,
            400
        );
        let (_, list) = get(port, "/missions");
        assert!(json_of(&list)["missions"].as_array().unwrap().is_empty());
    }

    #[test]
    fn a_stage_id_that_belongs_to_another_mission_is_not_taken_over() {
        let port = start_test_server();
        post(port, "/missions", r#"{"id":"p.a"}"#);
        let (status, body) = post(
            port,
            "/plans",
            r#"{"id":"p","stages":[{"id":"a"},{"id":"b"}]}"#,
        );
        assert_eq!(status, 409, "{body}");
        let (_, list) = get(port, "/missions");
        assert_eq!(json_of(&list)["missions"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn without_a_job_dispatcher_a_stage_is_dispatched_only_after_its_predecessors_completed() {
        let port = start_test_server();
        post(port, "/plans", PLAN);
        let (status, body) = post(port, "/missions/board-7.drill/dispatch", r#"{"node":"n1"}"#);
        assert_eq!(status, 409, "{body}");
        assert_eq!(json_of(&body)["waitingFor"], "board-7.mill");
        assert_eq!(
            post(port, "/missions/board-7.mill/dispatch", r#"{"node":"n1"}"#).0,
            200
        );
        post(port, "/missions/board-7.mill/start", "");
        // still running: the next stage keeps waiting
        assert_eq!(
            post(port, "/missions/board-7.drill/dispatch", r#"{"node":"n1"}"#).0,
            409
        );
        assert_eq!(post(port, "/missions/board-7.mill/complete", "").0, 200);
        assert_eq!(
            post(port, "/missions/board-7.drill/dispatch", r#"{"node":"n1"}"#).0,
            200
        );
        let (_, view) = get(port, "/plans/board-7");
        let view = json_of(&view);
        assert_eq!(view["status"], "running");
    }

    #[test]
    fn a_failed_stage_holds_back_the_stages_after_it_and_the_plan_reports_failed() {
        let port = start_test_server();
        post(port, "/plans", PLAN);
        post(port, "/missions/board-7.mill/dispatch", r#"{"node":"n1"}"#);
        post(port, "/missions/board-7.mill/start", "");
        assert_eq!(
            post(
                port,
                "/missions/board-7.mill/fail",
                r#"{"reason":"tool broke"}"#
            )
            .0,
            200
        );
        let (_, view) = get(port, "/plans/board-7");
        let view = json_of(&view);
        assert_eq!(view["status"], "failed");
        let stage = |name: &str| {
            view["stages"]
                .as_array()
                .unwrap()
                .iter()
                .find(|s| s["stage"] == name)
                .unwrap()
                .clone()
        };
        assert_eq!(stage("drill")["state"], "Blocked");
        assert_eq!(stage("inspect")["state"], "Blocked");
        assert_eq!(stage("inspect")["blocked_by"][0], "mill");
        // nothing after the failed stage can be dispatched
        assert_eq!(
            post(port, "/missions/board-7.drill/dispatch", r#"{"node":"n1"}"#).0,
            409
        );
    }

    #[test]
    fn the_replica_route_exports_one_record_per_mission() {
        let port = start_test_server();
        post(port, "/missions", r#"{"id":"m1"}"#);
        post(port, "/missions", r#"{"id":"m2"}"#);
        post(port, "/missions/m2/dispatch", r#"{"node":"node-a"}"#);
        let (status, body) = get(port, "/replica");
        assert_eq!(status, 200, "{body}");
        let records = json_of(&body)["records"].clone();
        assert_eq!(records.as_array().unwrap().len(), 2);
        assert_eq!(records[0]["key"], "mission/m1");
        assert!(records[0]["value"]
            .as_str()
            .unwrap()
            .contains(r#""owner":"orchestrator""#));
        assert_eq!(records[1]["generation"], 2);
        let (_, named) = get(port, "/replica?owner=orch-b");
        assert!(named.contains("orch-b"), "{named}");
        assert_eq!(get(port, "/replica?owner=").0, 400);
    }

    #[test]
    fn a_mission_in_flight_at_a_restart_stays_with_the_robot_the_dispatcher_names() {
        let _guard = net_test_lock();
        let (url, _rx) = fake_job_dispatcher_capturing(
            200,
            r#"{"Status":"assigned","AssignedRobot":"arm-3","Attempt":1}"#,
        );
        let path =
            std::env::temp_dir().join(format!("orc-server-{}-restart.json", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let mut before = MissionRegistry::load(path.clone()).unwrap();
        let mission = before.add("m1");
        mission.dispatch("arm-3").unwrap();
        mission.start().unwrap();
        before.persist();

        let server = bind("127.0.0.1:0").unwrap();
        let port = server.server_addr().to_ip().unwrap().port();
        let outbox_path =
            std::env::temp_dir().join(format!("orchestrator-server-test-outbox-{port}.json"));
        let _ = std::fs::remove_file(&outbox_path);
        let outbox = RemoteCloseOutbox::load(outbox_path).unwrap();
        let registry = MissionRegistry::load(path).unwrap();
        let options = ServerOptions {
            complete_without_grasp: true,
            ..ServerOptions::default()
        };
        thread::spawn(move || run(server, Some(url), outbox, registry, options));

        let started = std::time::Instant::now();
        while !get(port, "/missions/m1").1.contains("InProgress") {
            assert!(
                started.elapsed() < std::time::Duration::from_secs(10),
                "{}",
                get(port, "/missions/m1").1
            );
            thread::sleep(std::time::Duration::from_millis(50));
        }
        let (status, body) = post(
            port,
            "/missions/m1/complete",
            r#"{"attempt":1,"node":"arm-3"}"#,
        );
        assert_eq!(status, 200, "{body}");
    }

    fn takeover_body(proofs: &str) -> String {
        let value = r#"{"mission_id":"m1","status":"running","owner":"node-a","attempt":0}"#;
        format!(
            r#"{{"records":[{{"key":"mission/m1","value":{},"generation":1}}],"confirmed_stopped":{proofs}}}"#,
            serde_json::to_string(value).unwrap()
        )
    }

    #[test]
    fn the_takeover_route_does_not_exist_unless_it_is_switched_on() {
        let port = start_test_server();
        let (status, body) = post(port, "/replica/takeover", &takeover_body("[]"));
        assert_eq!(status, 404, "{body}");
        assert_eq!(get(port, "/missions/m1").0, 404, "nothing was adopted");
    }

    #[test]
    fn the_takeover_route_requeues_on_a_proof_and_keeps_the_mission_unknown_without_one() {
        let _guard = net_test_lock();
        let on = ServerOptions {
            takeover: true,
            ..ServerOptions::default()
        };
        let port = start_test_server_with(None, on.clone());
        let (status, body) = post(port, "/replica/takeover", &takeover_body("[]"));
        assert_eq!(status, 200, "{body}");
        assert_eq!(json_of(&body)["unconfirmed"][0], "m1");
        assert_eq!(
            json_of(&get(port, "/missions/m1").1)["state"]["Unknown"]["last_node"],
            "node-a"
        );

        let port = start_test_server_with(None, on);
        let proofs = r#"[{"owner":"node-a","mission_id":"m1","attempt":0}]"#;
        let (status, body) = post(port, "/replica/takeover", &takeover_body(proofs));
        assert_eq!(status, 200, "{body}");
        assert_eq!(json_of(&body)["requeued"][0], "m1");
        let mission = json_of(&get(port, "/missions/m1").1);
        assert_eq!(mission["state"], "Pending");
        assert_eq!(mission["attempt"], 1);
        // posting it again changes nothing: the mission is held now
        let (_, again) = post(port, "/replica/takeover", &takeover_body(proofs));
        assert_eq!(json_of(&again)["existing"][0], "m1");
    }

    #[test]
    fn with_a_dispatcher_a_proof_it_does_not_hold_does_not_count() {
        let _guard = net_test_lock();
        // nothing listens on this address: no acknowledgement can be read, so no proof counts
        let nobody = Some("http://127.0.0.1:9".to_string());
        let proofs = r#"[{"owner":"node-a","mission_id":"m1","attempt":0}]"#;
        let on = ServerOptions {
            takeover: true,
            ..ServerOptions::default()
        };
        let port = start_test_server_with(nobody.clone(), on.clone());
        let (status, body) = post(port, "/replica/takeover", &takeover_body(proofs));
        assert_eq!(status, 200, "{body}");
        assert_eq!(json_of(&body)["unconfirmed"][0], "m1");

        let trusting = ServerOptions {
            trust_takeover_proofs: true,
            ..on
        };
        let port = start_test_server_with(nobody, trusting);
        let (status, body) = post(port, "/replica/takeover", &takeover_body(proofs));
        assert_eq!(status, 200, "{body}");
        assert_eq!(json_of(&body)["requeued"][0], "m1");
    }

    #[test]
    fn the_takeover_route_refuses_what_it_cannot_read() {
        let _guard = net_test_lock();
        let port = start_test_server_with(
            None,
            ServerOptions {
                takeover: true,
                ..ServerOptions::default()
            },
        );
        assert_eq!(post(port, "/replica/takeover", "{").0, 400);
        assert_eq!(
            post(port, "/replica/takeover", r#"{"records":[],"extra":1}"#).0,
            400
        );
        assert_eq!(post(port, "/replica/takeover", r#"{"records":[],"confirmed_stopped":[{"owner":"a","mission_id":"m","attempt":1,"x":2}]}"#).0, 400);
    }

    /// A POST with extra header lines (each ends in CRLF), to show a lease the way a healer does.
    fn post_with_headers(port: u16, path: &str, body: &str, headers: &str) -> (u16, String) {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("connect must succeed");
        let raw_request = format!(
            "POST {path} HTTP/1.1\r\nHost: 127.0.0.1\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(raw_request.as_bytes()).unwrap();
        let mut raw = String::new();
        stream.read_to_string(&mut raw).unwrap();
        let (head, resp_body) = raw.split_once("\r\n\r\n").unwrap_or((raw.as_str(), ""));
        let status: u16 = head
            .lines()
            .next()
            .unwrap_or("")
            .split_whitespace()
            .nth(1)
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        (status, resp_body.to_string())
    }

    /// The header lines with which a healer shows the lease it holds.
    fn claim(lease: &str, id: &str, token: u64) -> String {
        format!("X-Healer-Lease: {lease}\r\nX-Healer-Id: {id}\r\nX-Healer-Token: {token}\r\n")
    }

    fn lease_token(body: &str) -> u64 {
        serde_json::from_str::<serde_json::Value>(body).unwrap()["token"]
            .as_u64()
            .unwrap()
    }

    #[test]
    fn a_recovery_without_any_lease_still_works_while_no_healer_holds_one() {
        let _guard = net_test_lock();
        let port = start_test_server();
        assert_eq!(post(port, "/nodes/node-a/recover", "").0, 200);
    }

    #[test]
    fn only_the_holder_of_the_healer_lease_may_recover_a_node() {
        let _guard = net_test_lock();
        let port = start_test_server();
        let (status, body) = post(
            port,
            "/leases/healer-of-cell-1/acquire",
            r#"{"holder":"cm5","ttlMs":30000}"#,
        );
        assert_eq!(status, 200, "{body}");
        let token = lease_token(&body);
        // a second healer is told who holds it
        let (status, body) = post(
            port,
            "/leases/healer-of-cell-1/acquire",
            r#"{"holder":"devhost"}"#,
        );
        assert_eq!(status, 409);
        assert!(body.contains("cm5"));
        // a recovery with no lease is refused while a healer holds the lease
        let (status, body) = post(port, "/nodes/node-a/recover", "");
        assert_eq!(status, 409);
        assert!(body.contains("not_lease_holder"));
        // the other healer, with a made-up token, is refused too
        let wrong = claim("healer-of-cell-1", "devhost", token);
        assert_eq!(
            post_with_headers(port, "/nodes/node-a/recover", "", &wrong).0,
            409
        );
        // the holder recovers
        let right = claim("healer-of-cell-1", "cm5", token);
        assert_eq!(
            post_with_headers(port, "/nodes/node-a/recover", "", &right).0,
            200
        );
        // after the release the lease is gone and the next healer can take it
        let release = format!(r#"{{"holder":"cm5","token":{token}}}"#);
        assert_eq!(
            post(port, "/leases/healer-of-cell-1/release", &release).0,
            200
        );
        assert_eq!(
            post_with_headers(port, "/nodes/node-a/recover", "", &right).0,
            409
        );
        assert_eq!(
            post(
                port,
                "/leases/healer-of-cell-1/acquire",
                r#"{"holder":"devhost"}"#
            )
            .0,
            200
        );
    }

    #[test]
    fn with_the_lease_required_a_recovery_without_one_is_refused() {
        let _guard = net_test_lock();
        let port = start_test_server_with(
            None,
            ServerOptions {
                require_healer_lease: true,
                ..ServerOptions::default()
            },
        );
        assert_eq!(post(port, "/nodes/node-a/recover", "").0, 409);
        let (_, body) = post(port, "/leases/healer-of-c/acquire", r#"{"holder":"h"}"#);
        let token = lease_token(&body);
        let own_claim = claim("healer-of-c", "h", token);
        assert_eq!(
            post_with_headers(port, "/nodes/node-a/recover", "", &own_claim).0,
            200
        );
        // a lease that is not a healer lease does not open the door
        let (_, other) = post(port, "/leases/other/acquire", r#"{"holder":"h"}"#);
        let other_claim = claim("other", "h", lease_token(&other));
        assert_eq!(
            post_with_headers(port, "/nodes/node-a/recover", "", &other_claim).0,
            409
        );
    }

    #[test]
    fn the_lease_routes_refuse_what_they_cannot_read_and_list_the_active_leases() {
        let _guard = net_test_lock();
        let port = start_test_server();
        assert_eq!(post(port, "/leases/healer-of-c/acquire", "{").0, 400);
        assert_eq!(
            post(
                port,
                "/leases/healer-of-c/acquire",
                r#"{"holder":"h","extra":1}"#
            )
            .0,
            400
        );
        assert_eq!(
            post(port, "/leases/healer-of-c/renew", r#"{"holder":"h"}"#).0,
            400
        );
        assert_eq!(
            post(port, "/leases/bad%20name/acquire", r#"{"holder":"h"}"#).0,
            400
        );
        let (_, body) = post(port, "/leases/healer-of-c/acquire", r#"{"holder":"h"}"#);
        let token = lease_token(&body);
        let (status, renewed) = post(
            port,
            "/leases/healer-of-c/renew",
            &format!(r#"{{"holder":"h","token":{token}}}"#),
        );
        assert_eq!(status, 200, "{renewed}");
        assert_eq!(
            post(
                port,
                "/leases/healer-of-c/renew",
                &format!(r#"{{"holder":"x","token":{token}}}"#)
            )
            .0,
            409
        );
        let (status, listed) = get(port, "/leases");
        assert_eq!(status, 200);
        assert!(listed.contains("healer-of-c"));
    }

    // ---- the global stop and the signed events of Job-Dispatcher ----

    fn request_with_headers(
        port: u16,
        method: &str,
        path: &str,
        body: &str,
        headers: &[(&str, &str)],
    ) -> (u16, String) {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("connect must succeed");
        let extra: String = headers
            .iter()
            .map(|(k, v)| format!("{k}: {v}\r\n"))
            .collect();
        let raw_request = format!(
            "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(raw_request.as_bytes()).unwrap();
        let mut raw = String::new();
        stream.read_to_string(&mut raw).unwrap();
        let (head, resp_body) = raw.split_once("\r\n\r\n").unwrap_or((raw.as_str(), ""));
        let status = head
            .lines()
            .next()
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        (status, resp_body.to_string())
    }

    fn estop_options(token: Option<&str>, admin: Option<&str>) -> ServerOptions {
        ServerOptions {
            token: token.map(str::to_string),
            estop: Some(crate::estop::EstopConfig {
                admin_token: admin.map(str::to_string),
                ..crate::estop::EstopConfig::default()
            }),
            ..ServerOptions::default()
        }
    }

    #[test]
    fn with_only_an_administrator_token_anyone_may_stop_and_only_it_releases() {
        let port = start_test_server_with(None, estop_options(None, Some("adm1n")));
        assert_eq!(post(port, "/estop", "{}").0, 200);
        assert_eq!(post(port, "/estop/release", "{}").0, 403);
        assert_eq!(
            request_with_auth(port, "POST", "/estop/release", "{}", Some("adm1n")).0,
            200
        );
    }

    #[test]
    fn the_stop_blocks_dispatch_and_start_but_not_closing() {
        let port = start_test_server();
        post(port, "/missions", r#"{"id":"m1"}"#);
        post(port, "/missions/m1/dispatch", r#"{"node":"node-a"}"#);
        post(port, "/missions", r#"{"id":"m2"}"#);
        let (status, body) = post(port, "/estop", r#"{"by":"ana","reason":"smoke"}"#);
        assert_eq!(status, 200, "{body}");
        assert!(
            body.contains("\"engaged\":true") && body.contains("m1"),
            "{body}"
        );
        assert_eq!(post(port, "/missions/m1/start", "").0, 423);
        assert_eq!(
            post(port, "/missions/m2/dispatch", r#"{"node":"node-a"}"#).0,
            423
        );
        assert_eq!(post(port, "/missions/m2/auto-dispatch", "").0, 423);
        // a mission can still be closed while the stop is engaged
        assert_eq!(post(port, "/missions/m1/cancel", "").0, 200);
        let (_, stats) = get(port, "/stats");
        assert!(
            stats.contains("\"estop\"") && stats.contains("\"engaged\":true"),
            "{stats}"
        );
    }

    #[test]
    fn the_stop_answers_to_anything_that_looks_like_a_request_and_is_idempotent() {
        let port = start_test_server();
        // an empty body, a body that is not JSON and a body with strange fields all engage it
        assert_eq!(post(port, "/estop", "").0, 200);
        let (status, body) = post(port, "/estop", "not json at all");
        assert_eq!(status, 200);
        assert!(body.contains("\"already_engaged\":true"), "{body}");
        assert_eq!(post(port, "/estop", r#"{"by":7}"#).0, 200);
        assert_eq!(get(port, "/estop").0, 200);
    }

    #[test]
    fn nothing_rearms_the_stop_but_an_explicit_release() {
        let port = start_test_server();
        post(port, "/estop", "{}");
        // other traffic does not clear it
        post(port, "/missions", r#"{"id":"m1"}"#);
        assert_eq!(
            post(port, "/missions/m1/dispatch", r#"{"node":"n"}"#).0,
            423
        );
        let (status, body) = post(port, "/estop/release", r#"{"by":"admin"}"#);
        assert_eq!(status, 200, "{body}");
        assert_eq!(
            post(port, "/missions/m1/dispatch", r#"{"node":"n"}"#).0,
            200
        );
        let (_, state) = get(port, "/estop");
        assert!(state.contains("\"engaged\":false"), "{state}");
    }

    #[test]
    fn an_operator_stops_but_only_the_administrator_releases() {
        let port = start_test_server_with(None, estop_options(Some("op"), Some("adm")));
        assert_eq!(request_with_auth(port, "POST", "/estop", "{}", None).0, 401);
        assert_eq!(
            request_with_auth(port, "POST", "/estop", "{}", Some("wrong")).0,
            401
        );
        assert_eq!(
            request_with_auth(port, "POST", "/estop", "{}", Some("op")).0,
            200
        );
        assert_eq!(
            request_with_auth(port, "POST", "/estop/release", "{}", Some("op")).0,
            403
        );
        let (_, still) = request_with_auth(port, "GET", "/estop", "", Some("op"));
        assert!(still.contains("\"engaged\":true"), "{still}");
        assert_eq!(
            request_with_auth(port, "POST", "/estop/release", "{}", Some("adm")).0,
            200
        );
        // the administrator may also stop
        assert_eq!(
            request_with_auth(port, "POST", "/estop", "{}", Some("adm")).0,
            200
        );
    }

    #[test]
    fn with_a_single_token_that_token_is_the_administrator() {
        let port = start_test_server_with(None, estop_options(Some("only"), None));
        assert_eq!(
            request_with_auth(port, "POST", "/estop", "{}", Some("only")).0,
            200
        );
        assert_eq!(
            request_with_auth(port, "POST", "/estop/release", "{}", Some("only")).0,
            200
        );
    }

    fn signed_headers(secret: &str, ts: &str, body: &str) -> (String, String) {
        (
            ts.to_string(),
            format!(
                "sha256={}",
                crate::hmac::sign(secret.as_bytes(), ts, body.as_bytes())
            ),
        )
    }

    fn events_options() -> ServerOptions {
        ServerOptions {
            // a token is set so that the signature, not the token, is what lets the event in
            token: Some("api-token".into()),
            job_events: Some(crate::job_events::JobEventsConfig {
                secret: b"hook-secret".to_vec(),
                max_skew_seconds: 300,
            }),
            ..ServerOptions::default()
        }
    }

    #[test]
    fn the_event_route_is_unknown_while_it_is_off() {
        let port = start_test_server();
        assert_eq!(post(port, "/events/job-dispatcher", "{}").0, 404);
    }

    #[test]
    fn a_signed_assignment_moves_a_pending_mission_to_dispatched() {
        let port = start_test_server_with(None, events_options());
        request_with_auth(
            port,
            "POST",
            "/missions",
            r#"{"id":"m1"}"#,
            Some("api-token"),
        );
        let body = r#"{"id":1,"type":"assigned","jobId":"m1","robotId":"r1","attempt":1,"atMs":1}"#;
        let now = (crate::logging::now_ms() / 1000).to_string();
        let (ts, sig) = signed_headers("hook-secret", &now, body);
        let (status, answer) = request_with_headers(
            port,
            "POST",
            "/events/job-dispatcher",
            body,
            &[("X-Hydra-Timestamp", &ts), ("X-Hydra-Signature", &sig)],
        );
        assert_eq!(status, 200, "{answer}");
        assert!(answer.contains("\"applied\":true"), "{answer}");
        let (_, mission) = request_with_auth(port, "GET", "/missions/m1", "", Some("api-token"));
        assert!(
            mission.contains("Dispatched") && mission.contains("r1"),
            "{mission}"
        );
        // the same event again changes nothing
        let (_, again) = request_with_headers(
            port,
            "POST",
            "/events/job-dispatcher",
            body,
            &[("X-Hydra-Timestamp", &ts), ("X-Hydra-Signature", &sig)],
        );
        assert!(again.contains("\"applied\":false"), "{again}");
        let (_, stats) = request_with_auth(port, "GET", "/stats", "", Some("api-token"));
        assert!(stats.contains("\"assigned\":2"), "{stats}");
    }

    #[test]
    fn an_unsigned_or_wrongly_signed_event_is_refused() {
        let port = start_test_server_with(None, events_options());
        let body = r#"{"id":1,"type":"assigned","jobId":"m1","robotId":"r1"}"#;
        let now = (crate::logging::now_ms() / 1000).to_string();
        // the bearer token of the API is not what lets an event in
        let (status, _) = request_with_auth(
            port,
            "POST",
            "/events/job-dispatcher",
            body,
            Some("api-token"),
        );
        assert_eq!(status, 400);
        let (ts, sig) = signed_headers("other-secret", &now, body);
        let (status, _) = request_with_headers(
            port,
            "POST",
            "/events/job-dispatcher",
            body,
            &[("X-Hydra-Timestamp", &ts), ("X-Hydra-Signature", &sig)],
        );
        assert_eq!(status, 401);
        let (ts, sig) = signed_headers("hook-secret", "1000", body);
        let (status, _) = request_with_headers(
            port,
            "POST",
            "/events/job-dispatcher",
            body,
            &[("X-Hydra-Timestamp", &ts), ("X-Hydra-Signature", &sig)],
        );
        assert_eq!(status, 401, "an old delivery is refused");
    }

    #[test]
    fn an_assignment_is_not_applied_while_the_stop_is_engaged() {
        let port = start_test_server_with(None, events_options());
        request_with_auth(
            port,
            "POST",
            "/missions",
            r#"{"id":"m1"}"#,
            Some("api-token"),
        );
        request_with_auth(port, "POST", "/estop", "{}", Some("api-token"));
        let body = r#"{"id":1,"type":"assigned","jobId":"m1","robotId":"r1","attempt":1}"#;
        let now = (crate::logging::now_ms() / 1000).to_string();
        let (ts, sig) = signed_headers("hook-secret", &now, body);
        let (_, answer) = request_with_headers(
            port,
            "POST",
            "/events/job-dispatcher",
            body,
            &[("X-Hydra-Timestamp", &ts), ("X-Hydra-Signature", &sig)],
        );
        assert!(
            answer.contains("\"applied\":false") && answer.contains("stop"),
            "{answer}"
        );
        // it was not taken as seen: sent again after the release, it applies
        request_with_auth(port, "POST", "/estop/release", "{}", Some("api-token"));
        let (_, answer) = request_with_headers(
            port,
            "POST",
            "/events/job-dispatcher",
            body,
            &[("X-Hydra-Timestamp", &ts), ("X-Hydra-Signature", &sig)],
        );
        assert!(answer.contains("\"applied\":true"), "{answer}");
    }

    #[test]
    fn a_stop_that_comes_during_a_dispatch_pass_hands_the_assignment_back() {
        let (dispatching, reached) = std::sync::mpsc::channel();
        let assigning = jd_assigning("arm-3", true);
        let (url, requests) = fake_job_dispatcher_routing(move |req: &str| {
            if req.starts_with("POST /dispatch ") {
                let _ = dispatching.send(());
                thread::sleep(std::time::Duration::from_millis(700));
            }
            assigning(req)
        });
        let port = start_test_server_with_job_dispatcher(Some(url));
        post(port, "/missions", r#"{"id":"m1"}"#);
        let caller = thread::spawn(move || post(port, "/missions/m1/auto-dispatch", ""));
        reached
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("the dispatch pass is asked for");
        assert_eq!(post(port, "/estop", "{}").0, 200);
        let (status, body) = caller.join().unwrap();
        assert_eq!(status, 423, "{body}");
        assert!(!get(port, "/missions/m1").1.contains("arm-3"));
        let seen: Vec<String> = requests.try_iter().collect();
        assert!(
            seen.iter().any(|r| r.starts_with("POST /jobs/requeue")),
            "{seen:?}"
        );
    }
}
