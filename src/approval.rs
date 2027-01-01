// =============================================================================
// HYDRA-UMC-ORCHESTRATOR - src/approval.rs
// Copyright (C) 2026 JuanenRac (Electro Hobby 3D) <electrohobby3d@gmail.com>
// GPL-3.0-or-later - see LICENSE
// =============================================================================
//! The signed approval of an operation that needs one (`params.requires_approval`).
//! The semantic planner signs `params.approval_proof` in the answer of its release
//! route: which task, who approved it and until when. Every doubt is a refusal.

use crate::hmac::hmac_sha256;
use serde_json::{Map, Value};

/// Names the file with the key the planner signs its releases with.
pub const RELEASE_KEY_ENV: &str = "HYDRA_UMC_RELEASE_KEY_FILE";
const MIN_KEY_BYTES: usize = 16;
/// The validity of an approval plus the tolerated difference of the clocks.
const MAX_REMAINING_MS: u64 = 3_605_000;

fn message(parts: [&str; 4]) -> Vec<u8> {
    let mut out = Vec::new();
    for part in std::iter::once("hydra-umc-release-proof-v1").chain(parts) {
        out.extend_from_slice(format!("{}:{part}", part.len()).as_bytes());
    }
    out
}

/// The signature of (operation id, plan fingerprint, approver, expiry) in hexadecimal.
pub fn sign(key: &[u8], parts: [&str; 4]) -> String {
    hmac_sha256(key, &message(parts))
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |d, (x, y)| d | (x ^ y)) == 0
}

/// Refuses an operation that needs an approval and does not carry a current,
/// genuine one for this very task and plan. `key` is `None` when no key is
/// configured or it cannot be read: then nothing that needs an approval passes.
pub fn check(
    operation_id: &str,
    params: &Map<String, Value>,
    key: Option<&[u8]>,
    now_ms: u64,
) -> Result<(), String> {
    match params.get("requires_approval") {
        None | Some(Value::Bool(false)) => return Ok(()),
        Some(_) => {}
    }
    let refuse = |why: &str| Err(format!("operation: it requires an approval and {why}"));
    let Some(proof) = params.get("approval_proof").and_then(Value::as_object) else {
        return refuse("carries no approval_proof");
    };
    let Some(key) = key.filter(|k| k.len() >= MIN_KEY_BYTES) else {
        return refuse("no usable release key is configured (HYDRA_UMC_RELEASE_KEY_FILE)");
    };
    let text = |name: &str| proof.get(name).and_then(Value::as_str).unwrap_or("");
    let expires = proof
        .get("expires_at_ms")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let parts = [
        text("operation_id"),
        text("plan_fingerprint"),
        text("approved_by"),
        &expires.to_string(),
    ];
    if !same(sign(key, parts).as_bytes(), text("signature").as_bytes()) {
        return refuse("the signature does not match");
    }
    let fingerprint = params
        .get("fingerprint")
        .and_then(Value::as_str)
        .unwrap_or("");
    if parts[0] != operation_id || parts[1].is_empty() || parts[1] != fingerprint {
        return refuse("the proof is for another task");
    }
    if parts[2].trim().is_empty() {
        return refuse("the proof names nobody");
    }
    if expires <= now_ms || expires - now_ms > MAX_REMAINING_MS {
        return refuse("the approval has expired");
    }
    Ok(())
}

/// `check` with the key file of the environment and the clock of this machine.
pub fn check_here(operation_id: &str, params: &Map<String, Value>) -> Result<(), String> {
    let key = std::env::var(RELEASE_KEY_ENV)
        .ok()
        .and_then(|path| std::fs::read(path).ok())
        .map(|raw| raw.trim_ascii().to_vec());
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(u64::MAX, |d| d.as_millis() as u64);
    check(operation_id, params, key.as_deref(), now_ms)
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &[u8] = b"release-key-of-the-test-0123456789";

    fn params(id: &str, expires: u64, approver: &str) -> Map<String, Value> {
        let signature = sign(KEY, [id, "f1", approver, &expires.to_string()]);
        serde_json::json!({"requires_approval": true, "fingerprint": "f1", "approval_proof": {"operation_id": id,
            "plan_fingerprint": "f1", "approved_by": approver, "expires_at_ms": expires, "signature": signature}})
        .as_object()
        .unwrap()
        .clone()
    }

    #[test]
    fn an_approval_is_needed_and_has_to_be_genuine_current_and_for_this_task() {
        let good = params("plan-a", 60_000, "ana");
        assert_eq!(check("plan-a", &good, Some(KEY), 1_000), Ok(()));
        assert!(check("plan-a", &good, None, 1_000).is_err());
        assert!(check("plan-a", &good, Some(b"another-key-another-key"), 1_000).is_err());
        assert!(check("plan-b", &good, Some(KEY), 1_000).is_err());
        assert!(check("plan-a", &good, Some(KEY), 60_000).is_err());
        assert!(check(
            "plan-a",
            &params("plan-a", 9_000_000, "ana"),
            Some(KEY),
            1_000
        )
        .is_err());
        assert!(check("plan-a", &params("plan-a", 60_000, " "), Some(KEY), 1_000).is_err());
        let mut forged = good.clone();
        forged["approval_proof"]["approved_by"] = "eve".into();
        assert!(check("plan-a", &forged, Some(KEY), 1_000).is_err());
        let mut bare = good.clone();
        bare.remove("approval_proof");
        assert!(check("plan-a", &bare, Some(KEY), 1_000).is_err());
        bare.remove("requires_approval");
        assert_eq!(check("plan-a", &bare, None, 1_000), Ok(()));
    }

    #[test]
    fn the_signature_matches_the_common_vector() {
        assert_eq!(
            sign(KEY, ["plan-a", "f1", "ana", "1000"]),
            "4a3fd608cf4bc972c9ecaf85a5331f19e4827e82788ec799b7049c90c9a6279c"
        );
    }
}
