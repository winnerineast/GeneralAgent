//! Heuristic Learning Compiler (`ReflexPack v2`, `arXiv:2612.48218`).
//! Mines repeated hotspots from `flight_recorder.jsonl` and compiles 4-artifact
//! bundles (`partition.json`, `code.py`, `diagnostics.py`, optional `scaffold.json`
//! + `output.gbnf`) verified through all 5 gates including `csa judge-patch`.

use crate::ipc::ControlState;
use crate::project_loop_mapreduce::discover_csa_root;
use crate::reflex_runtime::{compiled_root, sha256_bytes, verify_reflex_pack_all_gates};
use chrono::Utc;
use ga_core::durable::DurableStore;
use ga_core::ledger::FlightRecorder;
use ga_core::reflex::evaluate_partition_match;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;

fn sanitize_slug(raw: &str) -> Result<String, String> {
    let s = raw.trim().to_ascii_lowercase();
    if s.is_empty() || s.len() > 64 {
        return Err("slug must be 1..64 chars".into());
    }
    if !s.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_') {
        return Err("slug must contain only [a-z0-9-_]".into());
    }
    Ok(s)
}

/// Scan `flight_recorder.jsonl` for repeated operations (>=3) or local stalls/fallbacks (>=2).
pub fn mine_heuristic_hotspots(data_dir: &Path) -> Value {
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut failures: BTreeMap<String, usize> = BTreeMap::new();
    let mut sample_events: BTreeMap<String, String> = BTreeMap::new();

    if let Ok(raw) = fs::read_to_string(data_dir.join("flight_recorder.jsonl")) {
        for line in raw.lines().filter(|l| !l.trim().is_empty()) {
            let Ok(ev) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            let et = ev.get("event_type").and_then(|v| v.as_str()).unwrap_or("").trim();
            if et.is_empty() {
                continue;
            }
            let payload = ev.get("payload").cloned().unwrap_or(Value::Null);
            let sub = payload
                .get("milestone")
                .or_else(|| payload.get("kind"))
                .or_else(|| payload.get("server"))
                .or_else(|| payload.get("tool"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let key = if sub.is_empty() { et.to_string() } else { format!("{et}:{sub}") };
            *counts.entry(key.clone()).or_insert(0) += 1;
            let is_stall = et.contains("fallback")
                || et.contains("blocked")
                || et.contains("drift")
                || et.contains("violation")
                || payload.get("verified").and_then(|v| v.as_bool()) == Some(false);
            if is_stall {
                *failures.entry(key.clone()).or_insert(0) += 1;
            }
            sample_events.entry(key).or_insert_with(|| et.to_string());
        }
    }

    let mut candidates: Vec<Value> = counts
        .into_iter()
        .filter_map(|(key, count)| {
            let fail_count = *failures.get(&key).unwrap_or(&0);
            if count >= 3 || fail_count >= 2 {
                let priority = fail_count * 10 + count;
                Some(json!({
                    "hotspot_key": key,
                    "event_type": sample_events.get(&key).cloned().unwrap_or_default(),
                    "count": count,
                    "stall_or_block_count": fail_count,
                    "priority_score": priority,
                    "recommended_action": if fail_count >= 2 {
                        "compile_diagnostic_and_action_reflex_v2"
                    } else {
                        "compile_deterministic_action_reflex_v2"
                    },
                }))
            } else {
                None
            }
        })
        .collect();
    candidates.sort_by(|a, b| {
        b.get("priority_score")
            .and_then(|v| v.as_u64())
            .unwrap_or(0)
            .cmp(&a.get("priority_score").and_then(|v| v.as_u64()).unwrap_or(0))
    });
    candidates.truncate(20);
    json!({
        "ok": true,
        "schema": "heuristic_hotspots.v1",
        "count": candidates.len(),
        "candidates": candidates,
    })
}

fn run_csa_judge_on_pack_files(data_dir: &Path, repo_root: &Path, pack_dir: &Path) -> Result<bool, String> {
    let Some(csa_root) = discover_csa_root(data_dir, repo_root) else {
        return Ok(false);
    };
    let mut cmd = Command::new("python");
    crate::no_window(&mut cmd);
    cmd.env("PYTHONPATH", csa_root.join("src"))
        .env("PYTHONUTF8", "1")
        .args(["-X", "utf8", "-m", "csa_cli", "judge-patch", "--compact"]);
    let mut added = 0usize;
    for name in ["code.py", "diagnostics.py", "invariants.py", "partition.json", "scaffold.json"] {
        let f = pack_dir.join(name);
        if f.is_file() {
            cmd.arg("--file").arg(f);
            added += 1;
        }
    }
    if added == 0 {
        return Ok(false);
    }
    let out = cmd.output().map_err(|e| format!("spawn csa judge-patch failed: {e}"))?;
    let parsed: Value = serde_json::from_str(String::from_utf8_lossy(&out.stdout).trim())
        .map_err(|e| format!("csa judge-patch invalid JSON: {e}"))?;
    let veto = parsed.get("veto").and_then(|v| v.as_bool()).unwrap_or(false)
        || parsed.get("passed").and_then(|v| v.as_bool()) == Some(false);
    if veto {
        return Err(format!("csa judge-patch vetoed ReflexPack v2: {}", parsed.get("findings").unwrap_or(&Value::Null)));
    }
    Ok(true)
}

/// Compile and gate a 4-artifact `ReflexPack v2` bundle (Zero Deletion on updates).
pub fn compile_heuristic_pack_v2(state: &Arc<ControlState>, payload: &Value) -> Result<Value, (u16, String)> {
    let raw_slug = payload.get("slug").and_then(|v| v.as_str()).unwrap_or("");
    let slug = sanitize_slug(raw_slug).map_err(|e| (400, e))?;
    let description = payload
        .get("description")
        .and_then(|v| v.as_str())
        .unwrap_or("Compiled Heuristic ReflexPack v2")
        .to_string();
    let partition = payload
        .get("partition")
        .cloned()
        .ok_or_else(|| (400, "partition JSON object is required for ReflexPack v2".to_string()))?;
    if !partition.is_object() {
        return Err((400, "partition must be a JSON object".into()));
    }
    let code_py = payload
        .get("code_py")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| (400, "code_py is required".to_string()))?;
    let diagnostics_py = payload
        .get("diagnostics_py")
        .or_else(|| payload.get("invariants_py"))
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| (400, "diagnostics_py (or invariants_py) is required".to_string()))?;
    let tests_jsonl = payload
        .get("regression_tests_jsonl")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| (400, "regression_tests_jsonl is required".to_string()))?;

    // Gate 4 precondition: require >= 1 positive golden case AND >= 1 negative abstain case.
    let mut has_pos = false;
    let mut has_neg_abstain = false;
    for line in tests_jsonl.lines().filter(|l| !l.trim().is_empty()) {
        if let Ok(row) = serde_json::from_str::<Value>(line) {
            let kind = row.get("kind").and_then(|v| v.as_str()).unwrap_or("golden");
            if kind == "golden" {
                let expect = row.get("expect").cloned().unwrap_or(Value::Null);
                if expect.get("abstain").and_then(|v| v.as_bool()) == Some(true) {
                    has_neg_abstain = true;
                } else {
                    has_pos = true;
                    if let Some(inp) = row.get("input") {
                        if let Err(e) = evaluate_partition_match(&partition, inp) {
                            return Err((422, format!("golden positive input rejected by partition: {e}")));
                        }
                    }
                }
            }
        }
    }
    if !has_pos || !has_neg_abstain {
        return Err((
            422,
            format!("ReflexPack v2 requires both >=1 golden positive test and >=1 abstain negative test (has_pos={has_pos}, has_neg_abstain={has_neg_abstain})"),
        ));
    }

    let parity_threshold = payload
        .get("parity_threshold")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.98)
        .clamp(0.5, 1.0);
    let promote_now = payload.get("promote_now").and_then(|v| v.as_bool()).unwrap_or(true);
    let scaffold = payload.get("scaffold").cloned();
    let grammar_gbnf = payload.get("grammar_gbnf").and_then(|v| v.as_str()).map(str::to_string);

    let spec = json!({
        "slug": slug,
        "kind": "action",
        "version": 2,
        "status": if promote_now { "active" } else { "shadow" },
        "description": description,
        "triggers": payload.get("triggers").cloned().unwrap_or_else(|| json!([slug.replace('-', " ")])),
        "negative_triggers": payload.get("negative_triggers").cloned().unwrap_or_else(|| json!(["delete", "transfer $"])),
        "network_allowed": false,
        "max_runtime_ms": 5000,
        "spot_check_every": 20,
        "fallback_engine": "llama_server",
        "est_tokens_saved": payload.get("est_tokens_saved").and_then(|v| v.as_i64()).unwrap_or(800),
        "source_recipe_name": payload.get("source_hotspot").and_then(|v| v.as_str()).unwrap_or(""),
        "partition_file": "partition.json",
        "diagnostics_file": "diagnostics.py",
        "scaffold_file": if scaffold.is_some() { "scaffold.json" } else { "" },
        "grammar_file": if grammar_gbnf.is_some() { "output.gbnf" } else { "" },
        "parity_threshold": parity_threshold,
    });

    let tmp_dir = std::env::temp_dir().join(format!("ga-rfx-v2-{slug}-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&tmp_dir).map_err(|e| (500, e.to_string()))?;
    let _ = fs::write(tmp_dir.join("spec_or_rules.json"), serde_json::to_string_pretty(&spec).unwrap());
    let _ = fs::write(tmp_dir.join("partition.json"), serde_json::to_string_pretty(&partition).unwrap());
    let _ = fs::write(tmp_dir.join("code.py"), code_py);
    let _ = fs::write(tmp_dir.join("diagnostics.py"), diagnostics_py);
    let _ = fs::write(tmp_dir.join("invariants.py"), diagnostics_py);
    let _ = fs::write(tmp_dir.join("regression_tests.jsonl"), tests_jsonl);
    let _ = fs::write(tmp_dir.join("error_book.jsonl"), "");
    if let Some(sc) = &scaffold {
        let _ = fs::write(tmp_dir.join("scaffold.json"), serde_json::to_string_pretty(sc).unwrap());
    }
    if let Some(g) = &grammar_gbnf {
        let _ = fs::write(tmp_dir.join("output.gbnf"), g);
    }

    let csa_checked = match run_csa_judge_on_pack_files(&state.data_dir, &state.repo_root, &tmp_dir) {
        Ok(invoked) => invoked,
        Err(e) => {
            let _ = fs::remove_dir_all(&tmp_dir);
            return Err((422, e));
        }
    };
    let verify = verify_reflex_pack_all_gates(&state.repo_root, &tmp_dir, true);
    let all_passed = verify.get("all_passed").and_then(|v| v.as_bool()).unwrap_or(false);
    if !all_passed {
        let _ = fs::remove_dir_all(&tmp_dir);
        return Err((422, format!("ReflexPack v2 failed 5-gate verification: {verify}")));
    }

    let dst = compiled_root(&state.repo_root).join(&slug);
    if dst.is_dir() {
        let backup_dir = state.data_dir.join("reflex_archive").join(format!("{slug}-{}", Utc::now().format("%Y%m%d%H%M%S")));
        let _ = fs::create_dir_all(&backup_dir);
        for entry in fs::read_dir(&dst).into_iter().flatten().flatten() {
            let _ = fs::copy(entry.path(), backup_dir.join(entry.file_name()));
        }
    }
    fs::create_dir_all(&dst).map_err(|e| (500, e.to_string()))?;
    for entry in fs::read_dir(&tmp_dir).into_iter().flatten().flatten() {
        let _ = fs::copy(entry.path(), dst.join(entry.file_name()));
    }
    let _ = fs::remove_dir_all(&tmp_dir);

    let sha = sha256_bytes(code_py.as_bytes());
    if let Ok(store) = DurableStore::open(&state.data_dir.join("control.sqlite")) {
        let _ = store.upsert_compiled_reflex(
            &slug,
            "action",
            2,
            if promote_now { "active" } else { "shadow" },
            &sha,
            code_py.len() as i64,
            payload.get("source_hotspot").and_then(|v| v.as_str()).unwrap_or(""),
        );
    }
    {
        let _lg = state.ledger_lock.lock();
        if let Ok(mut lr) = FlightRecorder::open(&state.ledger_path) {
            let _ = lr.append(
                &slug,
                "heuristic_reflex_v2_compiled",
                "heuristic_compiler",
                json!({"version": 2, "csa_checked": csa_checked, "promoted": promote_now, "sha256": sha}),
            );
        }
    }
    Ok(json!({
        "ok": true,
        "slug": slug,
        "version": 2,
        "status": if promote_now { "active" } else { "shadow" },
        "csa_judge_checked": csa_checked,
        "parity_threshold": parity_threshold,
        "verify": verify,
        "path": dst.display().to_string(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mines_repeated_events_and_fallbacks_from_flight_recorder() {
        let dir = std::env::temp_dir().join(format!("ga-hminer-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let rows = [
            json!({"event_type":"project_milestone_finished","payload":{"milestone":"M1","verified":true}}),
            json!({"event_type":"project_milestone_finished","payload":{"milestone":"M1","verified":true}}),
            json!({"event_type":"project_milestone_finished","payload":{"milestone":"M1","verified":true}}),
            json!({"event_type":"project_refusal_local_fallback","payload":{"milestone":"V2-M6"}}),
            json!({"event_type":"project_refusal_local_fallback","payload":{"milestone":"V2-M6"}}),
            json!({"event_type":"rare_event","payload":{}}),
        ];
        let body: String = rows.iter().map(|r| format!("{r}\n")).collect();
        fs::write(dir.join("flight_recorder.jsonl"), body).unwrap();
        let res = mine_heuristic_hotspots(&dir);
        let _ = fs::remove_dir_all(&dir);
        assert_eq!(res["count"], json!(2));
        assert_eq!(res["candidates"][0]["hotspot_key"], json!("project_refusal_local_fallback:V2-M6"));
    }
}
