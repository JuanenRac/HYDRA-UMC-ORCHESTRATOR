// =============================================================================
// HYDRA-UMC-ORCHESTRATOR - src/grasp_camera.rs
// Copyright (C) 2026 JuanenRac (Electro Hobby 3D) <electrohobby3d@gmail.com>
// GPL-3.0-or-later - see LICENSE
// =============================================================================
//! The grasp step when the reading comes from a camera: does the camera see the part held by the gripper?
//!
//! The orchestrator asks `GET /detections` of the HYDRA-UMC-VISION-NODE that watches the robot
//! (`{"detections": [{"label", "confidence", "age_ms"}]}`) and decides by itself. `verified` needs the label of a held part with at
//! least `min_confidence`, in a frame taken after the grip and at most `max_age_ms` old, and no label of an empty gripper above
//! `max_contrary_confidence`. An empty gripper seen with `min_confidence`, with the held part at or below that limit, is `failed`.
//! Everything else is `unverified`: no camera for the robot, a camera that does not answer, an answer with one item that cannot be
//! understood, nothing seen, a frame that is old or from before the grip, a low confidence, or both things seen at once.
//!
//! The age of a frame is the one the vision node gives, so the clocks of the two machines do not have to agree.

use std::collections::BTreeMap;
use std::time::Duration;

use serde::Deserialize;
use serde_json::{json, Map, Value};

use crate::grasp::{is_plain_name, secret, unverified, Verdict};
use crate::job_dispatcher::http;

/// More detections than this is not an answer of the vision node (it lists at most 64).
const MAX_DETECTIONS: usize = 256;

/// The block `grasp_verification.camera` of the configuration file.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CameraSection {
    /// robot id -> base URL of the HYDRA-UMC-VISION-NODE whose camera watches that robot
    pub robots: Option<BTreeMap<String, String>>,
    pub token_env: Option<String>,
    /// the label the model gives to a part held by the gripper
    pub held_label: Option<String>,
    /// the labels the model gives to a gripper that holds nothing (may be empty)
    pub empty_labels: Option<Vec<String>>,
    pub min_confidence: Option<f64>,
    pub max_contrary_confidence: Option<f64>,
}

/// The checked settings.
#[derive(Debug, Clone)]
pub struct CameraConfig {
    pub robots: BTreeMap<String, String>,
    pub token: Option<String>,
    pub held_label: String,
    pub empty_labels: Vec<String>,
    pub min_confidence: f64,
    pub max_contrary_confidence: f64,
}

fn is_label(text: &str) -> bool {
    !text.trim().is_empty() && text.len() <= 128 && !text.chars().any(char::is_control)
}

pub fn build(section: &CameraSection) -> Result<CameraConfig, String> {
    let key = "grasp_verification.camera";
    let mut robots = BTreeMap::new();
    for (robot, url) in section.robots.clone().unwrap_or_default() {
        if !is_plain_name(&robot) || !(url.starts_with("http://") || url.starts_with("https://")) {
            return Err(format!(
                "{key}.robots: every entry is a robot id (A-Z a-z 0-9 _ . -) and an http:// or https:// address"
            ));
        }
        robots.insert(robot, url.trim_end_matches('/').to_string());
    }
    if robots.is_empty() {
        return Err(format!(
            "{key}.robots must name at least one robot and its camera"
        ));
    }
    let held_label = section.held_label.clone().unwrap_or_default();
    let empty_labels = section.empty_labels.clone().unwrap_or_default();
    if !is_label(&held_label) {
        return Err(format!(
            "{key}.held_label is required (1 to 128 characters)"
        ));
    }
    if empty_labels.len() > 16
        || empty_labels
            .iter()
            .any(|label| !is_label(label) || *label == held_label)
    {
        return Err(format!(
            "{key}.empty_labels: at most 16 labels, none of them the held_label"
        ));
    }
    let min_confidence = section.min_confidence.unwrap_or(0.8);
    if !(0.5..=1.0).contains(&min_confidence) {
        return Err(format!("{key}.min_confidence must be from 0.5 to 1"));
    }
    let max_contrary_confidence = section.max_contrary_confidence.unwrap_or(0.3);
    if !(0.0..min_confidence).contains(&max_contrary_confidence) {
        return Err(format!(
            "{key}.max_contrary_confidence must be from 0 to below min_confidence"
        ));
    }
    Ok(CameraConfig {
        robots,
        token: secret(&section.token_env)?,
        held_label,
        empty_labels,
        min_confidence,
        max_contrary_confidence,
    })
}

/// One item of the answer, or `None` when it cannot be understood.
fn item(value: &Value) -> Option<(&str, f64, u64)> {
    let label = value["label"].as_str()?;
    let confidence = value["confidence"]
        .as_f64()
        .filter(|c| (0.0..=1.0).contains(c))?;
    Some((label, confidence, value["age_ms"].as_u64()?))
}

/// The best confidence something was seen with, and how old that frame was.
type Sighting = (f64, u64);

/// What the answer of the vision node says. `asked_ms` is when it was asked and `answered_ms` when the answer arrived.
fn judge(
    camera: &CameraConfig,
    answer: &Value,
    gripped_at_ms: u64,
    asked_ms: u64,
    answered_ms: u64,
    max_age_ms: u64,
) -> Verdict {
    let Some(list) = answer["detections"]
        .as_array()
        .filter(|list| list.len() <= MAX_DETECTIONS)
    else {
        return unverified("camera_unreadable");
    };
    let travel = answered_ms.saturating_sub(asked_ms);
    // (confidence, oldest age) of the held part and of the empty gripper
    let mut held: Option<Sighting> = None;
    let mut empty: Option<Sighting> = None;
    let mut old = false;
    for value in list {
        let Some((label, confidence, age)) = item(value) else {
            return unverified("camera_unreadable");
        };
        let slot = if label == camera.held_label {
            &mut held
        } else if camera.empty_labels.iter().any(|l| l == label) {
            &mut empty
        } else {
            continue;
        };
        // the frame may be as old as its age plus the whole trip, and as early as its age before the question
        if age.saturating_add(travel) > max_age_ms || asked_ms.saturating_sub(age) < gripped_at_ms {
            old = true;
            continue;
        }
        if slot.is_none_or(|(best, _)| confidence > best) {
            *slot = Some((confidence, age + travel));
        }
    }
    if held.is_none() && empty.is_none() {
        return unverified(if old {
            "camera_frame_stale"
        } else {
            "part_not_seen"
        });
    }
    let held_confidence = held.map_or(0.0, |(c, _)| c);
    let empty_confidence = empty.map_or(0.0, |(c, _)| c);
    let mut readings = Map::new();
    readings.insert("held_confidence".into(), json!(held_confidence));
    readings.insert("empty_confidence".into(), json!(empty_confidence));
    if let Some((_, age)) = held.or(empty) {
        readings.insert("age_ms".into(), json!(age));
    }
    let (verdict, action, reason) = if held_confidence >= camera.min_confidence
        && empty_confidence <= camera.max_contrary_confidence
    {
        ("verified", "continue", "camera_sees_the_part_held")
    } else if empty_confidence >= camera.min_confidence
        && held_confidence <= camera.max_contrary_confidence
    {
        ("failed", "stop", "camera_sees_the_gripper_empty")
    } else if held_confidence > camera.max_contrary_confidence
        && empty_confidence > camera.max_contrary_confidence
    {
        ("unverified", "stop", "camera_ambiguous")
    } else {
        ("unverified", "stop", "camera_confidence_low")
    };
    Verdict {
        verdict,
        action,
        reasons: vec![reason.to_string()],
        readings,
    }
}

/// Asks the camera that watches `robot`. Never fails: what goes wrong is `unverified`.
pub fn verify(
    camera: &CameraConfig,
    robot: &str,
    gripped_at_ms: u64,
    max_age_ms: u64,
    timeout: Duration,
    clock: &dyn Fn() -> u64,
) -> Verdict {
    let Some(url) = camera.robots.get(robot) else {
        return unverified("no_camera_for_robot");
    };
    let asked = clock();
    if gripped_at_ms > asked {
        return unverified("grip_time_in_the_future");
    }
    let agent = http::AgentBuilder::new()
        .timeout_connect(timeout)
        .timeout(timeout)
        .build();
    let mut request = agent.get(&format!("{url}/detections"));
    if let Some(token) = &camera.token {
        request = request.set("Authorization", &format!("Bearer {token}"));
    }
    let Some(text) = request
        .call()
        .ok()
        .and_then(|response| response.into_string().ok())
    else {
        return unverified("camera_unavailable");
    };
    let answered = clock();
    let Ok(answer) = serde_json::from_str::<Value>(&text) else {
        return unverified("camera_unreadable");
    };
    judge(camera, &answer, gripped_at_ms, asked, answered, max_age_ms)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::grasp::GraspSection;
    use std::thread;

    const NOW: u64 = 1_000_000;

    fn section() -> CameraSection {
        CameraSection {
            robots: Some(BTreeMap::from([(
                "arm-1".into(),
                "http://127.0.0.1:1/".into(),
            )])),
            held_label: Some("part_held".into()),
            empty_labels: Some(vec!["gripper_empty".into()]),
            ..CameraSection::default()
        }
    }

    fn said(detections: Value) -> (&'static str, &'static str, String) {
        let camera = build(&section()).unwrap();
        let verdict = judge(
            &camera,
            &json!({ "detections": detections }),
            NOW - 1000,
            NOW,
            NOW + 10,
            500,
        );
        (verdict.verdict, verdict.action, verdict.reasons[0].clone())
    }

    fn seen(label: &str, confidence: f64, age_ms: u64) -> Value {
        json!({"label": label, "confidence": confidence, "age_ms": age_ms})
    }

    #[test]
    fn a_part_seen_clearly_in_a_fresh_frame_is_verified() {
        let (verdict, action, _) = said(json!([
            seen("part_held", 0.93, 120),
            seen("person", 0.99, 120),
            seen("gripper_empty", 0.1, 120),
        ]));
        assert_eq!((verdict, action), ("verified", "continue"));
    }

    #[test]
    fn anything_short_of_that_is_not_verified() {
        for (detections, verdict, reason) in [
            (json!([]), "unverified", "part_not_seen"),
            (
                json!([seen("person", 0.99, 10)]),
                "unverified",
                "part_not_seen",
            ),
            (
                json!([seen("part_held", 0.79, 10)]),
                "unverified",
                "camera_confidence_low",
            ),
            (
                json!([seen("part_held", 0.95, 10), seen("gripper_empty", 0.6, 10)]),
                "unverified",
                "camera_ambiguous",
            ),
            // 491 ms plus the 10 ms of the trip is more than 500
            (
                json!([seen("part_held", 0.95, 491)]),
                "unverified",
                "camera_frame_stale",
            ),
            (
                json!([seen("gripper_empty", 0.95, 10)]),
                "failed",
                "camera_sees_the_gripper_empty",
            ),
        ] {
            let answer = said(detections.clone());
            assert_eq!(
                (answer.0, answer.1, answer.2.as_str()),
                (verdict, "stop", reason),
                "{detections}"
            );
        }
    }

    #[test]
    fn a_frame_from_before_the_grip_does_not_count() {
        let camera = build(&section()).unwrap();
        let answer = json!({"detections": [seen("part_held", 0.99, 200)]});
        // the grip closed 100 ms ago and the frame is 200 ms old
        let verdict = judge(&camera, &answer, NOW - 100, NOW, NOW, 500);
        assert_eq!(verdict.reasons, ["camera_frame_stale"]);
        assert_eq!(
            judge(&camera, &answer, NOW - 200, NOW, NOW, 500).verdict,
            "verified"
        );
    }

    #[test]
    fn an_answer_that_is_not_understood_is_never_verified() {
        let camera = build(&section()).unwrap();
        let good = seen("part_held", 0.99, 10);
        for answer in [
            json!({}),
            json!([]),
            json!({"detections": {}}),
            json!({"detections": [good, {"label": "part_held"}]}),
            json!({"detections": [seen("part_held", 1.5, 10)]}),
            json!({"detections": [{"label": "part_held", "confidence": 0.99, "age_ms": -1}]}),
            json!({"detections": vec![good.clone(); MAX_DETECTIONS + 1]}),
        ] {
            let verdict = judge(&camera, &answer, NOW - 1000, NOW, NOW, 500);
            assert_eq!(verdict.reasons, ["camera_unreadable"], "{answer}");
            assert_eq!((verdict.verdict, verdict.action), ("unverified", "stop"));
        }
    }

    #[test]
    fn it_asks_the_camera_of_that_robot_and_no_other() {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let url = format!("http://{}", server.server_addr().to_ip().unwrap());
        thread::spawn(move || {
            for request in server.incoming_requests() {
                assert_eq!(request.url(), "/detections");
                let body =
                    r#"{"detections":[{"label":"part_held","confidence":0.97,"age_ms":20}]}"#;
                let _ = request.respond(tiny_http::Response::from_string(body));
            }
        });
        let mut camera = build(&section()).unwrap();
        camera.robots.insert("arm-1".into(), url);
        let wait = Duration::from_millis(1000);
        let verdict = verify(&camera, "arm-1", NOW - 100, 500, wait, &|| NOW);
        assert_eq!((verdict.verdict, verdict.action), ("verified", "continue"));
        assert_eq!(
            verify(&camera, "arm-2", NOW - 100, 500, wait, &|| NOW).reasons,
            ["no_camera_for_robot"]
        );
        camera
            .robots
            .insert("arm-1".into(), "http://127.0.0.1:1".into());
        assert_eq!(
            verify(&camera, "arm-1", NOW - 100, 500, wait, &|| NOW).reasons,
            ["camera_unavailable"]
        );
        assert_eq!(
            verify(&camera, "arm-1", NOW + 1, 500, wait, &|| NOW).reasons,
            ["grip_time_in_the_future"]
        );
    }

    #[test]
    fn the_block_is_checked_and_replaces_the_telemetry_settings() {
        let camera = build(&section()).unwrap();
        assert_eq!(
            (camera.min_confidence, camera.max_contrary_confidence),
            (0.8, 0.3)
        );
        assert_eq!(camera.robots["arm-1"], "http://127.0.0.1:1");
        for bad in [
            CameraSection {
                robots: None,
                ..section()
            },
            CameraSection {
                robots: Some(BTreeMap::from([("arm-1".into(), "camera".into())])),
                ..section()
            },
            CameraSection {
                held_label: None,
                ..section()
            },
            CameraSection {
                empty_labels: Some(vec!["part_held".into()]),
                ..section()
            },
            CameraSection {
                min_confidence: Some(0.2),
                ..section()
            },
            CameraSection {
                min_confidence: Some(f64::NAN),
                ..section()
            },
            CameraSection {
                max_contrary_confidence: Some(0.8),
                ..section()
            },
        ] {
            assert!(build(&bad).is_err(), "{bad:?}");
        }
        let on = GraspSection {
            enabled: true,
            camera: Some(section()),
            ..GraspSection::default()
        };
        let built = crate::grasp::build(Some(&on)).unwrap().unwrap();
        assert!(built.camera.is_some());
        let both = GraspSection {
            datalake_url: Some("http://d".into()),
            ..on
        };
        assert!(crate::grasp::build(Some(&both)).is_err());
    }
}
