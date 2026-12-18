// =============================================================================
// HYDRA-UMC-ORCHESTRATOR - src/grasp.rs
// Copyright (C) 2026 JuanenRac (Electro Hobby 3D) <electrohobby3d@gmail.com>
// GPL-3.0-or-later - see LICENSE
// =============================================================================
//! The grasp step: did the grip of the robot that holds a mission work?
//!
//! After a GRIP the caller asks `POST /missions/{id}/grasp-verify`. The orchestrator reads the telemetry of that robot from
//! HYDRA-UMC-DATALAKE (`GET /query`) and sends the readings to `POST /grasp/verify` of HYDRA-UMC-SEMANTIC-PLANNER, which judges them.
//! The step never moves anything and never changes the state of a mission; it only notes on the mission whether the grip of the
//! current attempt was verified.
//!
//! A mission is completed only with that note, unless `grasp_verification.require_for_completion` is `false`. With the requirement on
//! and no source of readings configured, no mission can be completed: it stays in progress until it is failed or cancelled.
//!
//! The rule is that what is not known is not a verified grip. A reading counts only when it was taken after the grip, is not older than
//! `max_age_ms`, is not from the future and is a finite number of the asked source, kind and field. One field that is missing, a page of
//! results that was cut, a data lake or planner that does not answer, an answer that is not understood, or a mission that changed while
//! it was being read: all of them give `unverified` with the action `stop`. `verified` is given only when the planner says `verified` and
//! `continue` about readings the orchestrator itself found fresh.
//!
//! With a `camera` block the reading is the camera's instead: the orchestrator asks the HYDRA-UMC-VISION-NODE that watches the robot
//! and judges the answer itself (`grasp_camera.rs`). The same rule holds.
//!
//! With `camera_and_sensor` set, the camera and the grip sensor are both asked and a grip is verified only when both agree.
//!
//! The route exists only when the section `grasp_verification` of the configuration file has `enabled: true`; otherwise it is unknown
//! (`404`).

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde::Deserialize;
use serde_json::{json, Map, Value};

use crate::job_dispatcher::http;

/// The sensors the planner understands.
pub const FIELDS: [&str; 3] = ["vacuum_kpa", "gripper_width_mm", "gripper_current_a"];
/// The most points one query asks for; a cut page means the newest reading may be missing, so it counts as unknown.
const QUERY_LIMIT: usize = 10_000;

/// The section `grasp_verification` of the configuration file.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GraspSection {
    #[serde(default)]
    pub enabled: bool,
    /// whether a mission is completed only after its grip was verified (not set means `true`)
    pub require_for_completion: Option<bool>,
    /// base URL of HYDRA-UMC-SEMANTIC-PLANNER
    pub planner_url: Option<String>,
    pub planner_token_env: Option<String>,
    /// base URL of HYDRA-UMC-DATALAKE
    pub datalake_url: Option<String>,
    pub datalake_token_env: Option<String>,
    /// the `kind` of the telemetry samples that carry the gripper readings
    pub kind: Option<String>,
    /// the readings that must all be there and fresh, a subset of `FIELDS`
    pub fields: Option<Vec<String>>,
    /// robot id -> `sourceId` of its telemetry; a robot that is not in the table is its own source
    pub sources: Option<BTreeMap<String, String>>,
    pub max_age_ms: Option<u64>,
    pub timeout_seconds: Option<f64>,
    /// the reading comes from a camera (see `grasp_camera.rs`) instead of the telemetry of the gripper; then none of
    /// `planner_url`, `datalake_url`, `kind`, `fields` and `sources` is used, and setting one stops the start
    pub camera: Option<crate::grasp_camera::CameraSection>,
    /// with a `camera` block AND the settings of the telemetry, ask both: a grip is verified only when the camera sees the part held
    /// and the grip sensor of the gripper agrees; either one saying the grip failed fails it. Off unless `true`: not set, a camera
    /// mixed with telemetry settings still stops the start
    pub camera_and_sensor: Option<bool>,
}

/// The checked settings of the step.
#[derive(Debug, Clone)]
pub struct GraspConfig {
    pub planner_url: String,
    pub planner_token: Option<String>,
    pub datalake_url: String,
    pub datalake_token: Option<String>,
    pub kind: String,
    pub fields: Vec<String>,
    pub sources: BTreeMap<String, String>,
    pub max_age_ms: u64,
    pub timeout: Duration,
    /// set when the camera is the source; the fields of the telemetry are then empty
    pub camera: Option<crate::grasp_camera::CameraConfig>,
    /// the camera and the grip sensor are both asked and must agree (`camera_and_sensor`)
    pub combined: bool,
}

/// A name that can be put in a query string as it is.
pub(crate) fn is_plain_name(text: &str) -> bool {
    !text.is_empty()
        && text.len() <= 128
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

fn base_url(key: &str, value: &Option<String>) -> Result<String, String> {
    let url = value
        .as_deref()
        .ok_or_else(|| format!("grasp_verification.{key} is required when enabled"))?;
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        return Err(format!(
            "grasp_verification.{key} must start with http:// or https://"
        ));
    }
    Ok(url.trim_end_matches('/').to_string())
}

pub(crate) fn secret(name: &Option<String>) -> Result<Option<String>, String> {
    match name {
        None => Ok(None),
        Some(var) => match std::env::var(var) {
            Ok(value) if !value.is_empty() => Ok(Some(value)),
            _ => Err(format!(
                "the environment variable {var} named in the configuration is empty or not set"
            )),
        },
    }
}

/// Whether completing a mission needs a verified grip: yes, unless the section says `require_for_completion: false`.
pub fn required_for_completion(section: Option<&GraspSection>) -> bool {
    section.and_then(|s| s.require_for_completion) != Some(false)
}

/// `None` when the section is absent or not enabled.
pub fn build(section: Option<&GraspSection>) -> Result<Option<GraspConfig>, String> {
    let Some(section) = section.filter(|s| s.enabled) else {
        return Ok(None);
    };
    let max_age_ms = section.max_age_ms.unwrap_or(500);
    if !(1..=60_000).contains(&max_age_ms) {
        return Err("grasp_verification.max_age_ms must be from 1 to 60000".into());
    }
    let seconds = section.timeout_seconds.unwrap_or(2.0);
    if !(seconds > 0.0 && seconds <= 10.0) {
        return Err("grasp_verification.timeout_seconds must be above 0 and at most 10".into());
    }
    let timeout = Duration::from_secs_f64(seconds);
    let telemetry = section.planner_url.is_some()
        || section.planner_token_env.is_some()
        || section.datalake_url.is_some()
        || section.datalake_token_env.is_some()
        || section.kind.is_some()
        || section.fields.is_some()
        || section.sources.is_some();
    let combined = section.camera_and_sensor == Some(true);
    if combined && !(section.camera.is_some() && telemetry) {
        return Err("grasp_verification.camera_and_sensor needs both a camera block and the settings of the grip sensor (planner_url, datalake_url, kind, fields)".into());
    }
    if let Some(camera) = &section.camera {
        if telemetry && !combined {
            return Err("grasp_verification: with a camera, remove planner_url, datalake_url, kind, fields, sources and their tokens (or set camera_and_sensor to use both)".into());
        }
        let camera = crate::grasp_camera::build(camera)?;
        if combined {
            let mut both = build_sensor(section, max_age_ms, timeout)?;
            both.camera = Some(camera);
            both.combined = true;
            return Ok(Some(both));
        }
        return Ok(Some(GraspConfig {
            planner_url: String::new(),
            planner_token: None,
            datalake_url: String::new(),
            datalake_token: None,
            kind: String::new(),
            fields: Vec::new(),
            sources: BTreeMap::new(),
            max_age_ms,
            timeout,
            camera: Some(camera),
            combined: false,
        }));
    }
    build_sensor(section, max_age_ms, timeout).map(Some)
}

/// The settings of the grip sensor (telemetry read from the data lake and judged by the planner).
fn build_sensor(
    section: &GraspSection,
    max_age_ms: u64,
    timeout: Duration,
) -> Result<GraspConfig, String> {
    let kind = section.kind.clone().unwrap_or_default();
    if !is_plain_name(&kind) {
        return Err(
            "grasp_verification.kind must be 1 to 128 characters of A-Z a-z 0-9 _ . -".into(),
        );
    }
    let fields = section.fields.clone().unwrap_or_default();
    let mut unique = fields.clone();
    unique.sort();
    unique.dedup();
    if fields.is_empty()
        || unique.len() != fields.len()
        || fields.iter().any(|f| !FIELDS.contains(&f.as_str()))
    {
        return Err(format!(
            "grasp_verification.fields must name at least one of {}, each once",
            FIELDS.join(", ")
        ));
    }
    let sources = section.sources.clone().unwrap_or_default();
    if sources.values().any(|source| !is_plain_name(source)) {
        return Err(
            "grasp_verification.sources: every source must be characters of A-Z a-z 0-9 _ . -"
                .into(),
        );
    }
    Ok(GraspConfig {
        planner_url: base_url("planner_url", &section.planner_url)?,
        planner_token: secret(&section.planner_token_env)?,
        datalake_url: base_url("datalake_url", &section.datalake_url)?,
        datalake_token: secret(&section.datalake_token_env)?,
        kind,
        fields,
        sources,
        max_age_ms,
        timeout,
        camera: None,
        combined: false,
    })
}

/// The answer of the step.
#[derive(Debug, Clone, PartialEq)]
pub struct Verdict {
    pub verdict: &'static str,
    pub action: &'static str,
    pub reasons: Vec<String>,
    pub readings: Map<String, Value>,
}

pub(crate) fn unverified(reason: impl Into<String>) -> Verdict {
    Verdict {
        verdict: "unverified",
        action: "stop",
        reasons: vec![reason.into()],
        readings: Map::new(),
    }
}

/// One step at a time: it waits for two other services and must not take every worker of the server.
#[derive(Debug, Default)]
pub struct Gate(AtomicBool);

pub struct Pass<'a>(&'a AtomicBool);

impl Gate {
    pub fn enter(&self) -> Option<Pass<'_>> {
        self.0
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()
            .map(|_| Pass(&self.0))
    }
}

impl Drop for Pass<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

fn authed(request: http::Request, token: &Option<String>) -> http::Request {
    match token {
        Some(token) => request.set("Authorization", &format!("Bearer {token}")),
        None => request,
    }
}

fn agent(config: &GraspConfig) -> http::Agent {
    http::AgentBuilder::new()
        .timeout_connect(config.timeout)
        .timeout(config.timeout)
        .build()
}

/// The newest point of `field` that falls in `[from_ms, now_ms]`, as (timestamp, value).
fn newest(
    points: &Value,
    source: &str,
    kind: &str,
    field: &str,
    from_ms: u64,
    now_ms: u64,
) -> Option<(u64, f64)> {
    points
        .as_array()?
        .iter()
        .filter_map(|point| {
            if point["sourceId"] != source || point["kind"] != kind || point["field"] != field {
                return None;
            }
            let at = point["timestamp"].as_u64()?;
            let value = point["value"].as_f64().filter(|v| v.is_finite())?;
            (from_ms..=now_ms).contains(&at).then_some((at, value))
        })
        .max_by_key(|(at, _)| *at)
}

fn read_field(
    config: &GraspConfig,
    source: &str,
    field: &str,
    from_ms: u64,
    now_ms: u64,
) -> Result<(u64, f64), String> {
    let url = format!(
        "{}/query?sourceId={source}&kind={}&field={field}&start={from_ms}&before={}&limit={QUERY_LIMIT}",
        config.datalake_url,
        config.kind,
        now_ms + 1
    );
    let text = authed(agent(config).get(&url), &config.datalake_token)
        .call()
        .map_err(|_| "telemetry_unavailable".to_string())?
        .into_string()
        .map_err(|_| "telemetry_unavailable".to_string())?;
    let points: Value =
        serde_json::from_str(&text).map_err(|_| "telemetry_unreadable".to_string())?;
    // a full page may have left the newest points out
    if points.as_array().is_none_or(|all| all.len() >= QUERY_LIMIT) {
        return Err("telemetry_unreadable".to_string());
    }
    newest(&points, source, &config.kind, field, from_ms, now_ms)
        .ok_or_else(|| format!("{field}_unknown_or_stale"))
}

/// What the planner said, believed only in the shapes it may take.
fn judge(answer: &Value) -> (&'static str, &'static str, Vec<String>) {
    let reasons: Vec<String> = answer["reasons"]
        .as_array()
        .map(|all| {
            all.iter()
                .filter_map(|r| r.as_str())
                .take(16)
                .map(|r| r.chars().take(80).collect())
                .collect()
        })
        .unwrap_or_default();
    match (answer["verdict"].as_str(), answer["action"].as_str()) {
        (Some("verified"), Some("continue")) => ("verified", "continue", reasons),
        (Some("failed"), _) => ("failed", "stop", reasons),
        (Some("unverified"), Some("ask_confirmation")) => {
            ("unverified", "ask_confirmation", reasons)
        }
        (Some("unverified"), _) => ("unverified", "stop", reasons),
        _ => (
            "unverified",
            "stop",
            vec!["planner_answer_not_understood".to_string()],
        ),
    }
}

/// Asks the camera that watches `robot`, or reads its telemetry since the grip and asks the planner, or both when the camera and
/// the grip sensor must agree. Never fails: what goes wrong is `unverified`.
pub fn verify(
    config: &GraspConfig,
    robot: &str,
    gripped_at_ms: u64,
    clock: &dyn Fn() -> u64,
) -> Verdict {
    let Some(camera) = &config.camera else {
        return verify_sensor(config, robot, gripped_at_ms, clock);
    };
    let seen = crate::grasp_camera::verify(
        camera,
        robot,
        gripped_at_ms,
        config.max_age_ms,
        config.timeout,
        clock,
    );
    if !config.combined {
        return seen;
    }
    combine(seen, verify_sensor(config, robot, gripped_at_ms, clock))
}

/// The two judgements of one grip. `verified` needs both; a grip either one calls failed is failed; anything else is unverified.
/// The evidence of each keeps its own name (`camera_...`, `sensor_...`) so that a person can see which one doubted.
fn combine(camera: Verdict, sensor: Verdict) -> Verdict {
    let good = |v: &Verdict| v.verdict == "verified" && v.action == "continue";
    let (verdict, action) = if good(&camera) && good(&sensor) {
        ("verified", "continue")
    } else if camera.verdict == "failed" || sensor.verdict == "failed" {
        ("failed", "stop")
    } else {
        ("unverified", "stop")
    };
    let mut reasons = Vec::new();
    let mut readings = Map::new();
    for (name, part) in [("camera", camera), ("sensor", sensor)] {
        reasons.extend(part.reasons.iter().map(|r| format!("{name}:{r}")));
        for (key, value) in part.readings {
            readings.insert(format!("{name}_{key}"), value);
        }
    }
    Verdict {
        verdict,
        action,
        reasons,
        readings,
    }
}

/// Reads the telemetry of the grip sensor since the grip and asks the planner.
fn verify_sensor(
    config: &GraspConfig,
    robot: &str,
    gripped_at_ms: u64,
    clock: &dyn Fn() -> u64,
) -> Verdict {
    let source = config.sources.get(robot).map_or(robot, String::as_str);
    if !is_plain_name(source) {
        return unverified("no_telemetry_source");
    }
    let now = clock();
    let from = gripped_at_ms.max(now.saturating_sub(config.max_age_ms));
    if from > now {
        return unverified("grip_time_in_the_future");
    }
    let mut readings = Map::new();
    let mut oldest = u64::MAX;
    for field in &config.fields {
        match read_field(config, source, field, from, now) {
            Ok((at, value)) => {
                oldest = oldest.min(at);
                readings.insert(field.clone(), json!(value));
            }
            Err(reason) => return unverified(reason),
        }
    }
    // the age is taken when the readings leave, so the time spent reading them counts
    let age = clock().saturating_sub(oldest);
    if age > config.max_age_ms {
        return unverified("telemetry_stale");
    }
    let mut sensors = readings.clone();
    sensors.insert("age_ms".to_string(), json!(age));
    let body = json!({"evidence": {"sensors": sensors}}).to_string();
    let url = format!("{}/grasp/verify", config.planner_url);
    let answer = authed(agent(config).post(&url), &config.planner_token)
        .set("Content-Type", "application/json")
        .send_string(&body)
        .ok()
        .and_then(|response| response.into_string().ok())
        .and_then(|text| serde_json::from_str::<Value>(&text).ok());
    let Some(answer) = answer else {
        return Verdict {
            readings,
            ..unverified("planner_unavailable")
        };
    };
    let (verdict, action, reasons) = judge(&answer);
    Verdict {
        verdict,
        action,
        reasons,
        readings,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use std::thread;

    const NOW: u64 = 1_000_000;

    /// A stand-in for both services: `/query` answers the points of the asked field, anything else the verdict. Keeps what it got.
    fn fake(points: Value, verdict: &'static str) -> (String, Arc<Mutex<Vec<String>>>) {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let url = format!("http://{}", server.server_addr().to_ip().unwrap());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&seen);
        thread::spawn(move || {
            for mut request in server.incoming_requests() {
                let target = request.url().to_string();
                let mut body = String::new();
                std::io::Read::read_to_string(request.as_reader(), &mut body).unwrap();
                log.lock().unwrap().push(format!("{target} {body}"));
                let answer = if target.starts_with("/query") {
                    let all = points.as_array().cloned().unwrap_or_default();
                    let wanted: Vec<Value> = all
                        .into_iter()
                        .filter(|p| {
                            target.contains(&format!("field={}&", p["field"].as_str().unwrap()))
                        })
                        .collect();
                    Value::Array(wanted).to_string()
                } else {
                    verdict.to_string()
                };
                let _ = request.respond(tiny_http::Response::from_string(answer));
            }
        });
        (url, seen)
    }

    fn config(url: &str) -> GraspConfig {
        build(Some(&GraspSection {
            enabled: true,
            planner_url: Some(url.to_string()),
            datalake_url: Some(url.to_string()),
            kind: Some("gripper_state".to_string()),
            fields: Some(vec!["vacuum_kpa".into(), "gripper_width_mm".into()]),
            sources: Some(BTreeMap::from([("arm-1".into(), "robot-A-1".into())])),
            ..GraspSection::default()
        }))
        .unwrap()
        .unwrap()
    }

    fn point(field: &str, timestamp: u64, value: f64) -> Value {
        json!({"sourceId": "robot-A-1", "kind": "gripper_state", "field": field, "timestamp": timestamp, "value": value})
    }

    const VERIFIED: &str = r#"{"verdict":"verified","action":"continue","reasons":[]}"#;

    fn run(points: Value, planner: &'static str, gripped: u64) -> (Verdict, Vec<String>) {
        let (url, seen) = fake(points, planner);
        let verdict = verify(&config(&url), "arm-1", gripped, &|| NOW);
        let log = seen.lock().unwrap().clone();
        (verdict, log)
    }

    fn section(url: &str) -> GraspSection {
        GraspSection {
            enabled: true,
            planner_url: Some(url.to_string()),
            datalake_url: Some(url.to_string()),
            kind: Some("gripper_state".to_string()),
            fields: Some(vec!["vacuum_kpa".into()]),
            ..GraspSection::default()
        }
    }

    fn refused(section: GraspSection) -> String {
        match build(Some(&section)) {
            Ok(_) => panic!("the configuration should have been refused"),
            Err(e) => e,
        }
    }

    #[test]
    fn names_are_plain_only_in_the_allowed_characters_and_length() {
        assert!(is_plain_name("robot-A_1.2"));
        assert!(!is_plain_name(""));
        assert!(!is_plain_name("a b"));
        assert!(!is_plain_name("a/b"));
        assert!(is_plain_name(&"a".repeat(128)));
        assert!(!is_plain_name(&"a".repeat(129)));
    }

    #[test]
    fn a_configuration_that_cannot_work_stops_the_start() {
        assert!(refused(section("ftp://host")).contains("must start with http:// or https://"));
        let mut missing = section("http://host:1");
        missing.planner_url = None;
        assert!(refused(missing).contains("planner_url is required"));
        let mut planner = section("http://host:1");
        planner.planner_token_env = Some("ORCH_TEST_NO_SUCH_PLANNER_TOKEN".into());
        assert!(refused(planner).contains("empty or not set"));
        let mut lake = section("http://host:1");
        lake.datalake_token_env = Some("ORCH_TEST_NO_SUCH_LAKE_TOKEN".into());
        assert!(refused(lake).contains("empty or not set"));
        let mut sources = section("http://host:1");
        sources.sources = Some(BTreeMap::from([(
            "arm-1".to_string(),
            "bad name".to_string(),
        )]));
        assert!(refused(sources).contains("grasp_verification.sources"));
        let mut mixed = section("http://host:1");
        mixed.camera = Some(crate::grasp_camera::CameraSection::default());
        assert!(refused(mixed).contains("with a camera, remove"));
        let camera_only = GraspSection {
            enabled: true,
            camera: Some(crate::grasp_camera::CameraSection::default()),
            ..GraspSection::default()
        };
        assert!(refused(camera_only).contains("camera.robots must name"));
    }

    fn both_section(url: &str, camera_url: &str) -> GraspSection {
        GraspSection {
            enabled: true,
            camera_and_sensor: Some(true),
            planner_url: Some(url.to_string()),
            datalake_url: Some(url.to_string()),
            kind: Some("gripper_state".to_string()),
            fields: Some(vec!["vacuum_kpa".into()]),
            camera: Some(crate::grasp_camera::CameraSection {
                robots: Some(BTreeMap::from([("arm-1".into(), camera_url.to_string())])),
                held_label: Some("part_held".into()),
                empty_labels: Some(vec!["gripper_empty".into()]),
                ..Default::default()
            }),
            ..GraspSection::default()
        }
    }

    /// A stand-in camera that answers `GET /detections` with the given list.
    fn camera(list: Value) -> String {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let url = format!("http://{}", server.server_addr().to_ip().unwrap());
        thread::spawn(move || {
            for request in server.incoming_requests() {
                let body = json!({ "detections": list }).to_string();
                let _ = request.respond(tiny_http::Response::from_string(body));
            }
        });
        url
    }

    fn both(detections: Value, points: Value, planner: &'static str) -> (Verdict, Vec<String>) {
        let (url, seen) = fake(points, planner);
        let section = both_section(&url, &camera(detections));
        let config = build(Some(&section)).unwrap().unwrap();
        let verdict = verify(&config, "arm-1", NOW - 400, &|| NOW);
        let log = seen.lock().unwrap().clone();
        (verdict, log)
    }

    fn held() -> Value {
        json!([{"label": "part_held", "confidence": 0.95, "age_ms": 20}])
    }

    fn empty() -> Value {
        json!([{"label": "gripper_empty", "confidence": 0.95, "age_ms": 20}])
    }

    fn pressure() -> Value {
        json!([{"sourceId": "arm-1", "kind": "gripper_state", "field": "vacuum_kpa", "timestamp": NOW - 100, "value": -60.0}])
    }

    #[test]
    fn camera_and_grip_sensor_together_verify_only_when_both_agree() {
        let (verdict, log) = both(held(), pressure(), VERIFIED);
        assert_eq!((verdict.verdict, verdict.action), ("verified", "continue"));
        assert_eq!(
            verdict.reasons,
            ["camera:camera_sees_the_part_held".to_string()]
        );
        assert!(verdict.readings.contains_key("camera_held_confidence"));
        assert!(verdict.readings.contains_key("sensor_vacuum_kpa"));
        // the sensor was really asked
        assert!(log.iter().any(|l| l.starts_with("/query")));
        assert!(log.iter().any(|l| l.starts_with("/grasp/verify")));
    }

    #[test]
    fn a_camera_that_sees_the_part_is_not_enough_when_the_grip_sensor_doubts() {
        let (verdict, _) = both(
            held(),
            pressure(),
            r#"{"verdict":"unverified","action":"stop","reasons":["vacuum_low"]}"#,
        );
        assert_eq!((verdict.verdict, verdict.action), ("unverified", "stop"));
        assert!(verdict.reasons.contains(&"sensor:vacuum_low".to_string()));
        // no reading from the sensor at all
        let (verdict, _) = both(held(), json!([]), VERIFIED);
        assert_eq!((verdict.verdict, verdict.action), ("unverified", "stop"));
        assert!(verdict.reasons.iter().any(|r| r.starts_with("sensor:")));
    }

    #[test]
    fn a_grip_sensor_that_agrees_is_not_enough_when_the_camera_doubts() {
        let (verdict, _) = both(json!([]), pressure(), VERIFIED);
        assert_eq!((verdict.verdict, verdict.action), ("unverified", "stop"));
        assert_eq!(verdict.reasons[0], "camera:part_not_seen");
        let off = both_section("http://127.0.0.1:1", "http://127.0.0.1:1");
        let mut config = build(Some(&off)).unwrap().unwrap();
        config.timeout = Duration::from_millis(300);
        let verdict = verify(&config, "arm-1", NOW - 400, &|| NOW);
        assert_eq!((verdict.verdict, verdict.action), ("unverified", "stop"));
    }

    #[test]
    fn either_one_seeing_a_failed_grip_fails_it() {
        let (verdict, _) = both(empty(), pressure(), VERIFIED);
        assert_eq!((verdict.verdict, verdict.action), ("failed", "stop"));
        let (verdict, _) = both(
            held(),
            pressure(),
            r#"{"verdict":"failed","action":"stop","reasons":["no_vacuum"]}"#,
        );
        assert_eq!((verdict.verdict, verdict.action), ("failed", "stop"));
    }

    #[test]
    fn using_both_must_be_asked_for_and_needs_both_sources() {
        // a camera mixed with sensor settings still stops the start unless the switch is on
        let mut off = both_section("http://host:1", "http://host:2");
        off.camera_and_sensor = None;
        assert!(refused(off).contains("with a camera, remove"));
        // the switch with only one of the two sources
        let mut no_camera = both_section("http://host:1", "http://host:2");
        no_camera.camera = None;
        assert!(refused(no_camera).contains("camera_and_sensor needs both"));
        let mut no_sensor = both_section("http://host:1", "http://host:2");
        no_sensor.planner_url = None;
        no_sensor.datalake_url = None;
        no_sensor.kind = None;
        no_sensor.fields = None;
        assert!(refused(no_sensor).contains("camera_and_sensor needs both"));
        // each half is still checked
        let mut bad_fields = both_section("http://host:1", "http://host:2");
        bad_fields.fields = Some(vec!["speed".into()]);
        assert!(refused(bad_fields).contains("grasp_verification.fields"));
        let mut bad_camera = both_section("http://host:1", "http://host:2");
        bad_camera.camera.as_mut().unwrap().held_label = None;
        assert!(refused(bad_camera).contains("held_label"));
        let ok = build(Some(&both_section("http://host:1", "http://host:2")))
            .unwrap()
            .unwrap();
        assert!(ok.combined && ok.camera.is_some() && !ok.fields.is_empty());
    }

    #[test]
    fn a_robot_without_a_usable_source_or_a_grip_from_the_future_is_unverified() {
        let config = config("http://127.0.0.1:1");
        let nameless = verify(&config, "not a name", NOW - 10, &|| NOW);
        assert_eq!(nameless.reasons, ["no_telemetry_source"]);
        let early = verify(&config, "arm-1", NOW + 1000, &|| NOW);
        assert_eq!(early.reasons, ["grip_time_in_the_future"]);
        assert_eq!((early.verdict, early.action), ("unverified", "stop"));
    }

    #[test]
    fn fresh_readings_that_the_planner_accepts_are_verified() {
        let points = json!([
            point("vacuum_kpa", NOW - 300, -10.0),
            point("vacuum_kpa", NOW - 100, -60.0),
            point("gripper_width_mm", NOW - 200, 12.5),
        ]);
        let (verdict, log) = run(points, VERIFIED, NOW - 400);
        assert_eq!((verdict.verdict, verdict.action), ("verified", "continue"));
        // the newest value of each field, with the age of the oldest of them
        assert!(log.last().unwrap().ends_with(
            r#"{"evidence":{"sensors":{"age_ms":200,"gripper_width_mm":12.5,"vacuum_kpa":-60.0}}}"#
        ));
        assert!(log[0].contains(
            "sourceId=robot-A-1&kind=gripper_state&field=vacuum_kpa&start=999600&before=1000001"
        ));
    }

    #[test]
    fn a_missing_old_or_foreign_reading_is_never_verified_and_the_planner_is_not_asked() {
        let mut other = point("gripper_width_mm", NOW - 10, 12.0);
        other["sourceId"] = json!("robot-B-2");
        for width in [
            None,
            Some(point("gripper_width_mm", NOW - 501, 12.0)), // older than max_age_ms
            Some(point("gripper_width_mm", NOW - 450, 12.0)), // from before the grip
            Some(point("gripper_width_mm", NOW + 50, 12.0)),  // from the future
            Some(other),
        ] {
            let mut points = vec![point("vacuum_kpa", NOW - 100, -60.0)];
            points.extend(width);
            let (verdict, log) = run(Value::Array(points), VERIFIED, NOW - 400);
            assert_eq!((verdict.verdict, verdict.action), ("unverified", "stop"));
            assert_eq!(verdict.reasons, ["gripper_width_mm_unknown_or_stale"]);
            assert!(log.iter().all(|line| line.starts_with("/query")));
        }
    }

    #[test]
    fn a_planner_answer_is_believed_only_in_its_own_shapes() {
        let said = |text: &str| judge(&serde_json::from_str(text).unwrap());
        assert_eq!(said(VERIFIED).0, "verified");
        for text in [
            r#"{"verdict":"verified","action":"stop"}"#,
            r#"{"verdict":"verified"}"#,
            r#"{"verdict":"unverified","action":"continue"}"#,
            r#"{}"#,
            r#"[]"#,
        ] {
            let (verdict, action, _) = said(text);
            assert_eq!((verdict, action), ("unverified", "stop"), "{text}");
        }
        assert_eq!(
            said(r#"{"verdict":"failed","action":"continue"}"#).1,
            "stop"
        );
    }

    #[test]
    fn services_that_do_not_answer_give_unverified() {
        let mut off = config("http://127.0.0.1:1");
        off.timeout = Duration::from_millis(500);
        let verdict = verify(&off, "arm-1", NOW - 10, &|| NOW);
        assert_eq!(verdict.reasons, ["telemetry_unavailable"]);
        assert_eq!(verdict.verdict, "unverified");
        let points = json!([
            point("vacuum_kpa", NOW - 5, -60.0),
            point("gripper_width_mm", NOW - 5, 12.0),
        ]);
        let (verdict, _) = run(points, "not json", NOW - 10);
        assert_eq!(verdict.reasons, ["planner_unavailable"]);
        assert_eq!(
            verify(&off, "no such/robot", NOW - 10, &|| NOW).reasons,
            ["no_telemetry_source"]
        );
        assert_eq!(
            verify(&off, "arm-1", NOW + 10, &|| NOW).reasons,
            ["grip_time_in_the_future"]
        );
    }

    #[test]
    fn the_section_is_off_by_default_and_checked_when_on() {
        assert!(build(None).unwrap().is_none());
        assert!(build(Some(&GraspSection::default())).unwrap().is_none());
        let on = GraspSection {
            enabled: true,
            planner_url: Some("http://p".into()),
            datalake_url: Some("http://d".into()),
            kind: Some("gripper_state".into()),
            fields: Some(vec!["vacuum_kpa".into()]),
            ..GraspSection::default()
        };
        assert_eq!(build(Some(&on)).unwrap().unwrap().max_age_ms, 500);
        for bad in [
            GraspSection {
                fields: Some(vec![]),
                ..on.clone()
            },
            GraspSection {
                fields: Some(vec!["speed".into()]),
                ..on.clone()
            },
            GraspSection {
                planner_url: None,
                ..on.clone()
            },
            GraspSection {
                kind: Some("a&b".into()),
                ..on.clone()
            },
            GraspSection {
                max_age_ms: Some(0),
                ..on.clone()
            },
        ] {
            assert!(build(Some(&bad)).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn a_verified_grip_is_required_unless_the_file_says_otherwise() {
        assert!(required_for_completion(None));
        assert!(required_for_completion(Some(&GraspSection::default())));
        let off: GraspSection =
            serde_json::from_str(r#"{"require_for_completion": false}"#).unwrap();
        assert!(!required_for_completion(Some(&off)));
    }

    #[test]
    fn one_step_at_a_time() {
        let gate = Gate::default();
        let first = gate.enter();
        assert!(first.is_some() && gate.enter().is_none());
        drop(first);
        assert!(gate.enter().is_some());
    }
}
