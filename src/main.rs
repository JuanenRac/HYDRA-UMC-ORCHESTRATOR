// HYDRA-UMC-ORCHESTRATOR - entry point
// Copyright (C) 2026 JuanenRac (Electro Hobby 3D) <electrohobby3d@gmail.com>
// GPL-3.0-or-later - see LICENSE
//
// Why Rust for this specific service: this process is the one with the
// most authority over the fleet - it is what sends the global E-STOP and
// arbitrates which robot gets which mission. That role needs deterministic,
// low-latency coordination (no garbage collector pauses that could delay a
// safety-critical stop) and compile-time memory/type safety (a crash or a
// data race here does not stay local - it can leave the whole swarm without
// its coordinator mid-mission). Go, used by two of this orchestrator's own
// children (JOB-DISPATCHER, NODE-HEALING), is a fine fit for their simpler,
// more isolated jobs; it is not the right trade-off for the "brain" itself.
//
// Bare invocation stays a minimal skeleton: prints identity and exits 0.
// The distributed swarm coordination logic (mission queue integration,
// PTP-synced dispatch, fleet-wide health aggregation) is built out
// incrementally on top of this entry point. Real logic lands as pure,
// no-I/O modules first (see mission.rs) - the same "real logic before
// real transport" sequencing used across this ecosystem's other v0
// passes - wired to a real gRPC/network layer only once there is a real
// peer (JOB-DISPATCHER, NODE-HEALING) on the other end to talk to.
//
// `mission-demo` runs the real mission.rs state machine end-to-end
// (dispatch -> in-progress -> node failure -> recovery -> idempotent
// cancel -> completion) against an in-memory MissionRegistry and prints
// every real transition, so the logic is exercisable without a server.
//
// `serve` (job_dispatcher.rs, new) is the real "full chain" this session
// wired together: a mission added via POST /missions is also submitted
// to HYDRA-UMC-JOB-DISPATCHER's own real queue when --job-dispatcher-url
// is set, and POST /missions/:id/auto-dispatch asks Job-Dispatcher to
// run one real scheduling pass (its own tool-aware/fairness routing -
// mission.rs never had any of its own) and transitions this mission's
// local state using whichever robot it actually assigned. Still no real
// gRPC wiring - this is the mission-
// queue integration named above, not the PTP-synced dispatch or
// fleet-wide health aggregation, and it grants no new physical
// authority: it makes the exact same routing decision Job-Dispatcher
// already made for real reachable from here, not a new one.

mod approval;
mod config;
mod estop;
mod failover;
mod grasp;
mod grasp_camera;
mod health_grpc;
mod hmac;
mod host_guard;
mod job_dispatcher;
mod job_events;
mod lease;
mod logging;
mod mission;
mod outbox;
mod plan;
mod replica;
mod server;
mod server_identity;
mod service_metrics;
#[cfg(test)]
mod simulation_bench;
mod swarm_push;

use mission::{CancelOutcome, MissionRegistry, MissionState};

const VERSION: &str = env!("CARGO_PKG_VERSION");
const ROLE: &str = "Distributed swarm manager: coordinates SWARM-SYNC, PATH-PLANNER-3D, JOB-DISPATCHER and NODE-HEALING as a single unified robot fleet.";

fn state_label(state: &MissionState) -> String {
    match state {
        MissionState::Pending => "Pending".to_string(),
        MissionState::Dispatched { node } => format!("Dispatched(node={node})"),
        MissionState::InProgress { node } => format!("InProgress(node={node})"),
        MissionState::Unknown { last_node } => format!("Unknown(last_node={last_node})"),
        MissionState::Completed { node } => format!("Completed(node={node})"),
        MissionState::Cancelled => "Cancelled".to_string(),
        MissionState::Failed { reason } => format!("Failed({reason})"),
    }
}

fn run_mission_demo() {
    let mut registry = MissionRegistry::new();

    registry.add("mission-1").dispatch("node-a").unwrap();
    registry.add("mission-2").dispatch("node-a").unwrap();
    registry.add("mission-3").dispatch("node-b").unwrap();
    registry.get_mut("mission-1").unwrap().start().unwrap();
    registry.get_mut("mission-3").unwrap().start().unwrap();
    for id in ["mission-1", "mission-2", "mission-3"] {
        println!(
            "[orchestrator] {id}: dispatched -> {}",
            state_label(&registry.get(id).unwrap().state)
        );
    }

    println!(
        "[orchestrator] node-a reported UNREACHABLE by NODE-HEALING - recovering its missions"
    );
    let requeued = registry.recover_node_unavailable("node-a");
    for id in &requeued {
        println!(
            "[orchestrator] {id}: requeued -> {}",
            state_label(&registry.get(id).unwrap().state)
        );
    }
    println!(
        "[orchestrator] mission-3: unaffected (different node) -> {}",
        state_label(&registry.get("mission-3").unwrap().state)
    );

    let outcome = registry.get_mut("mission-2").unwrap().cancel().unwrap();
    println!(
        "[orchestrator] mission-2: cancel() -> {outcome:?} -> {}",
        state_label(&registry.get("mission-2").unwrap().state)
    );
    let outcome = registry.get_mut("mission-2").unwrap().cancel().unwrap();
    println!(
        "[orchestrator] mission-2: cancel() again (idempotent) -> {outcome:?} -> {}",
        state_label(&registry.get("mission-2").unwrap().state)
    );
    assert_eq!(outcome, CancelOutcome::AlreadyCancelled);

    registry.get_mut("mission-3").unwrap().complete().unwrap();
    println!(
        "[orchestrator] mission-3: complete() -> {}",
        state_label(&registry.get("mission-3").unwrap().state)
    );

    registry.add("mission-4").dispatch("node-c").unwrap();
    registry
        .get_mut("mission-4")
        .unwrap()
        .fail("no healthy node accepted redispatch after 3 attempts")
        .unwrap();
    println!(
        "[orchestrator] mission-4: fail() -> {}",
        state_label(&registry.get("mission-4").unwrap().state)
    );

    println!("[orchestrator] final registry state:");
    for m in registry.all() {
        println!(
            "  {}: {} (terminal={})",
            m.id,
            state_label(&m.state),
            m.is_terminal()
        );
    }
}

fn find_flag(args: &[String], flag: &str) -> Option<String> {
    args.iter()
        .position(|a| a == flag)
        .and_then(|i| args.get(i + 1))
        .cloned()
}

/// Runs the `serve` command. `main()` has to tell a fatal startup failure
/// apart from a clean shutdown, because a process supervisor (systemd,
/// Docker, a deploy script's health check) that watches the exit code must
/// not see "0 = success" for an Orchestrator that never started serving.
/// Returns `false` for every fatal path, `true` only once `server::run()`
/// itself returns (an intentional clean shutdown); `main()` maps `false`
/// to a nonzero exit code.
fn run_serve(args: &[String]) -> bool {
    let addr = find_flag(args, "--addr").unwrap_or_else(|| "127.0.0.1".to_string());
    let port = find_flag(args, "--port").unwrap_or_else(|| "8114".to_string());
    let bind_addr = format!("{addr}:{port}");
    let job_dispatcher_url = find_flag(args, "--job-dispatcher-url");
    if let Some(url) = job_dispatcher_url.as_deref() {
        if url.starts_with("https://") {
            crate::log_line!("fatal: --job-dispatcher-url must start with http:// (https is not supported), not {url:?}");
            return false;
        }
    }
    // The API that dispatches, completes and fails the missions of the
    // fleet: on a network address it needs a token. The environment
    // variable is the way to give it, a command-line value shows up in the
    // process list.
    let token = find_flag(args, "--token")
        .or_else(|| std::env::var("ORCHESTRATOR_TOKEN").ok())
        .filter(|t| !t.is_empty());
    // The signing key of HYDRA-UMC-SERVER, from a file (never from the command line): with it a signed token of the server is accepted, nothing is open and
    // a viewer may read but not change. Off unless it is given.
    let identity_key = match find_flag(args, "--identity-key-file")
        .or_else(|| std::env::var("ORCHESTRATOR_IDENTITY_KEY_FILE").ok())
        .filter(|path| !path.is_empty())
    {
        Some(path) => match server_identity::load_identity_key(&path) {
            Ok(key) => Some(key),
            Err(problem) => {
                crate::log_line!("fatal: --identity-key-file: {problem}");
                return false;
            }
        },
        None => None,
    };
    let allow_anonymous = args.iter().any(|a| a == "--allow-anonymous");
    let require_attempt = args.iter().any(|a| a == "--require-attempt");
    // Taking over the replicated registry of another orchestrator (POST /replica/takeover) is off unless asked for.
    let takeover = args.iter().any(|a| a == "--takeover");
    // A recovery request is accepted only from the holder of a healer lease (see lease.rs); off unless asked for or ORCHESTRATOR_REQUIRE_HEALER_LEASE=1.
    let require_healer_lease = args.iter().any(|a| a == "--require-healer-lease")
        || std::env::var("ORCHESTRATOR_REQUIRE_HEALER_LEASE").is_ok_and(|v| v.trim() == "1");
    // Replicating the registry: pushed to a swarm-sync node every few seconds, only with --swarm-sync-url.
    let swarm_push = match find_flag(args, "--swarm-sync-url").filter(|u| !u.is_empty()) {
        None => None,
        Some(url) => {
            if !url.starts_with("http://") {
                crate::log_line!(
                    "fatal: --swarm-sync-url must start with http:// (https is not supported), not {url:?}"
                );
                return false;
            }
            let interval_s = match find_flag(args, "--swarm-sync-interval-s") {
                None => swarm_push::DEFAULT_INTERVAL_S,
                Some(value) => match value.parse::<u64>() {
                    Ok(n) if (1..=3600).contains(&n) => n,
                    _ => {
                        crate::log_line!("fatal: --swarm-sync-interval-s must be a whole number from 1 to 3600, not {value:?}");
                        return false;
                    }
                },
            };
            let owner = find_flag(args, "--orchestrator-name")
                .or_else(|| std::env::var("ORCHESTRATOR_NAME").ok())
                .filter(|n| !n.is_empty())
                .unwrap_or_else(|| "orchestrator".to_string());
            if !mission::is_valid_mission_id(&owner) {
                crate::log_line!("fatal: --orchestrator-name must be a plain name (letters, digits, - _ .), not {owner:?}");
                return false;
            }
            Some(swarm_push::PushConfig {
                url,
                token: find_flag(args, "--swarm-sync-token")
                    .or_else(|| std::env::var("SWARM_SYNC_TOKEN").ok())
                    .filter(|t| !t.is_empty()),
                owner,
                interval: std::time::Duration::from_secs(interval_s),
            })
        }
    };
    let lease_max_ttl_ms = match find_flag(args, "--lease-max-ttl-ms") {
        None => 0,
        Some(value) => match value.parse::<u64>() {
            Ok(n) if n >= lease::MIN_TTL_MS => n,
            _ => {
                crate::log_line!("fatal: --lease-max-ttl-ms must be a whole number of at least {} milliseconds, not {value:?}", lease::MIN_TTL_MS);
                return false;
            }
        },
    };
    let log_format = find_flag(args, "--log-format")
        .or_else(|| std::env::var("ORCHESTRATOR_LOG_FORMAT").ok())
        .unwrap_or_else(|| "text".to_string());
    match logging::parse_format(&log_format) {
        Some(json) => logging::set_json(json),
        None => {
            crate::log_line!("fatal: --log-format must be text or json, not {log_format:?}");
            return false;
        }
    }
    let keep_finished = match find_flag(args, "--keep-finished") {
        None => 0,
        Some(value) => match value.parse::<usize>() {
            Ok(n) => n,
            Err(_) => {
                crate::log_line!("fatal: --keep-finished must be a whole number, not {value:?}");
                return false;
            }
        },
    };
    if let Some(problem) = server::startup_problem(
        &bind_addr,
        token.as_deref(),
        allow_anonymous || identity_key.is_some(),
    ) {
        crate::log_line!("fatal: {problem}");
        return false;
    }
    // Job-Dispatcher refuses to listen on a network address without a
    // token, so the calls this orchestrator makes to it carry one too.
    if let Some(dispatcher_token) = find_flag(args, "--job-dispatcher-token")
        .or_else(|| std::env::var("JOB_DISPATCHER_TOKEN").ok())
        .filter(|t| !t.is_empty())
    {
        job_dispatcher::set_token(dispatcher_token);
    }
    // where the real, durable pending-remote-close outbox lives
    // (see outbox.rs's own module doc) - same "./data" convention this
    // ecosystem's other services already use for their own real
    // persisted state (e.g. HYDRA-UMC-SERVER's data/settings.json).
    let data_dir = find_flag(args, "--data-dir").unwrap_or_else(|| "data".to_string());
    let outbox_path = std::path::PathBuf::from(&data_dir).join("pending_remote_closes.json");

    let close_outbox = match outbox::RemoteCloseOutbox::load(outbox_path.clone()) {
        Ok(outbox) => outbox,
        Err(e) => {
            crate::log_line!(
                "fatal: could not load the pending remote-close outbox at {}: {e}",
                outbox_path.display()
            );
            return false;
        }
    };

    // the real
    // durable MissionRegistry snapshot - same "./data" convention as the
    // pending remote-close outbox above. Any mission reloaded as
    // `Unknown` (was Dispatched/InProgress at last persist) is requeued
    // to `Pending` right here, once, before this process ever serves a
    // real request - mirroring how the outbox's own reconciliation runs
    // immediately at startup rather than waiting for its first retry
    // interval.
    // the optional configuration file: the global stop (always on, this only tunes it) and the signed events of Job-Dispatcher (off)
    let file_config = match find_flag(args, "--config")
        .or_else(|| std::env::var("ORCHESTRATOR_CONFIG").ok())
        .filter(|p| !p.is_empty())
    {
        None => config::FileConfig::default(),
        Some(path) => match config::load(&path) {
            Ok(file) => file,
            Err(e) => {
                crate::log_line!("fatal: {e}");
                return false;
            }
        },
    };
    let node_robots = match config::node_robots(&file_config) {
        Ok(table) => table,
        Err(e) => {
            crate::log_line!("fatal: {e}");
            return false;
        }
    };
    let grasp_config = match grasp::build(file_config.grasp_verification.as_ref()) {
        Ok(built) => built,
        Err(e) => {
            crate::log_line!("fatal: {e}");
            return false;
        }
    };
    let require_grasp = grasp::required_for_completion(file_config.grasp_verification.as_ref());
    if require_grasp && grasp_config.is_none() {
        crate::log_line!("warning: no mission can be completed: a verified grip is required and grasp_verification is not enabled (set it up, or set grasp_verification.require_for_completion to false)");
    }
    let (estop_config, job_events_config) = match config::build(&file_config, &data_dir) {
        Ok(built) => built,
        Err(e) => {
            crate::log_line!("fatal: {e}");
            return false;
        }
    };
    // the health service over gRPC: off unless the configuration turns it on; the token falls back to the one of the HTTP API
    let health_grpc_config =
        match config::health_grpc(&file_config, token.as_deref(), identity_key.as_deref()) {
            Ok(built) => built,
            Err(e) => {
                crate::log_line!("fatal: {e}");
                return false;
            }
        };
    let missions_path = std::path::PathBuf::from(&data_dir).join("missions.json");
    let mut registry = match MissionRegistry::load(missions_path.clone()) {
        Ok(registry) => registry,
        Err(e) => {
            crate::log_line!(
                "fatal: could not load the mission registry at {}: {e}",
                missions_path.display()
            );
            return false;
        }
    };
    // with a job-dispatcher it is asked first who holds each of them (see `server::run`); without one they are requeued here
    let recovered = if job_dispatcher_url.is_some() {
        Vec::new()
    } else {
        registry.recover_unknown_missions()
    };
    if !recovered.is_empty() {
        crate::log_line!(
            "requeued {} mission(s) reloaded as Unknown after an unclean shutdown: {}",
            recovered.len(),
            recovered.join(", ")
        );
    }

    match server::bind(&bind_addr) {
        Ok(bound) => {
            crate::log_line!("HTTP API listening on {bind_addr}");
            crate::log_line!("POST /missions, GET /missions, GET /missions/:id,");
            crate::log_line!(
                "POST /missions/:id/{{dispatch,auto-dispatch,start,complete,cancel,fail}},"
            );
            crate::log_line!("POST /nodes/:node/recover, GET /stats, GET /health");
            crate::log_line!("POST /estop (the global stop, always available), GET /estop, POST /estop/release (administrator)");
            if estop_config.server_url.is_none() {
                crate::log_line!("warning: estop.server_url is not set - the stop only blocks dispatching here and is not forwarded to HYDRA-UMC-SERVER");
            }
            if job_events_config.is_some() {
                crate::log_line!(
                    "POST /events/job-dispatcher accepts the signed events of job-dispatcher"
                );
            }
            if let Some(grpc) = &health_grpc_config {
                crate::log_line!(
                    "gRPC health service (Check, Watch) on {}{}",
                    grpc.listen,
                    if grpc.token.is_some() {
                        ", bearer token required"
                    } else {
                        ""
                    }
                );
            }
            if identity_key.is_some() {
                crate::log_line!("tokens of HYDRA-UMC-SERVER accepted: every route needs an identity (GET /health too), a viewer may read but not change");
            }
            if token.is_some() {
                crate::log_line!("bearer token required on every route except GET /health");
            } else if identity_key.is_none() && !server::is_loopback_addr(&addr) {
                crate::log_line!("WARNING: --allow-anonymous - this API is open to the network");
            }
            if require_attempt {
                crate::log_line!("start/complete/fail must carry the mission's current attempt");
            }
            match &job_dispatcher_url {
                Some(url) => crate::log_line!("real jobs will be submitted to job-dispatcher at {url}"),
                None => crate::log_line!("--job-dispatcher-url not set - missions stay local-only, auto-dispatch disabled"),
            }
            crate::log_line!("pending remote-close outbox: {}", outbox_path.display());
            crate::log_line!("mission registry: {}", missions_path.display());
            server::run(
                bound,
                job_dispatcher_url,
                close_outbox,
                registry,
                server::ServerOptions {
                    token,
                    identity_key,
                    require_attempt,
                    keep_finished,
                    takeover,
                    require_healer_lease,
                    lease_max_ttl_ms,
                    swarm_push,
                    estop: Some(estop_config),
                    job_events: job_events_config,
                    trust_takeover_proofs: config::trust_takeover_proofs(&file_config),
                    health_grpc: health_grpc_config,
                    metrics: config::metrics_enabled(&file_config),
                    node_robots,
                    grasp: grasp_config,
                    complete_without_grasp: !require_grasp,
                },
            );
            true
        }
        Err(e) => {
            crate::log_line!("fatal: could not start HTTP server on {bind_addr}: {e}");
            false
        }
    }
}

/// `standby`: watches the primary orchestrator and, when it has been silent for `--misses` rounds in a row, takes the replicated registry
/// over once and returns. No robot can acknowledge a stop yet, so every mission that was in flight stays `Unknown` (it is not dispatched a
/// second time); the missions that were only queued are adopted as they were. After the takeover the registry is on disk and `serve` is
/// started by whoever supervises the process. `false` for every fatal path.
fn run_standby(args: &[String]) -> bool {
    let flag = |name: &str| find_flag(args, name);
    let env = |name: &str| std::env::var(name).ok();
    let options = match failover::StandbyOptions::from_flags(&flag, &env) {
        Ok(options) => options,
        Err(problem) => {
            crate::log_line!("fatal: {problem}");
            return false;
        }
    };
    let Some(mut standby) = failover::Standby::new(failover::Limits {
        misses: options.misses,
    }) else {
        crate::log_line!("fatal: --misses must be at least 1");
        return false;
    };
    let missions_path = std::path::PathBuf::from(&options.data_dir).join("missions.json");
    let mut registry = match MissionRegistry::load(missions_path.clone()) {
        Ok(registry) => registry,
        Err(e) => {
            crate::log_line!(
                "fatal: could not load the mission registry at {}: {e}",
                missions_path.display()
            );
            return false;
        }
    };
    let mut peer = failover::HttpPeer::new(
        &options.primary_url,
        options.token.clone(),
        &options.primary_name,
    );
    crate::log_line!(
        "standby: watching {} every {} s; it takes the registry over after {} silent round(s) in a row",
        options.primary_url,
        options.interval.as_secs(),
        options.misses
    );
    let mut stop_source: Box<dyn failover::StopSource> = match &options.dispatcher_url {
        Some(url) => {
            crate::log_line!("standby: a stop is proven by the acknowledgements kept at {url}; a mission without one stays Unknown, none is dispatched again");
            Box::new(failover::HttpStopProof::new(
                url,
                options.dispatcher_token.clone(),
            ))
        }
        None => {
            crate::log_line!("no stop proof is configured (--dispatcher-url): the missions in flight will stay Unknown, none is dispatched again");
            Box::new(failover::NoStopProof)
        }
    };
    let report = failover::run_until_takeover(
        &mut standby,
        &mut peer,
        stop_source.as_mut(),
        &mut registry,
        || std::thread::sleep(options.interval),
        |step| {
            if let failover::Step::PrimarySilent(n) = step {
                crate::log_line!(
                    "standby: the primary did not answer ({n} of {})",
                    options.misses
                );
            }
        },
    );
    crate::log_line!(
        "standby: took the registry over from {}: {} adopted, {} requeued, {} unconfirmed (left Unknown), {} already held, {} rejected; saved to {}",
        options.primary_url,
        report.adopted.len(),
        report.requeued.len(),
        report.unconfirmed.len(),
        report.existing.len(),
        report.rejected.len(),
        missions_path.display()
    );
    true
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(|s| s.as_str()) {
        Some("mission-demo") => run_mission_demo(),
        Some("standby") => {
            if !run_standby(&args[1..]) {
                std::process::exit(1);
            }
        }
        Some("serve") => {
            if !run_serve(&args[1..]) {
                std::process::exit(1);
            }
        }
        _ => {
            println!("HYDRA-UMC-ORCHESTRATOR v{VERSION}");
            println!("{ROLE}");
        }
    }
}
