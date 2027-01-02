//! Unified view of scheduled autonomy jobs (`autonomy_targets` + `job_runs`)
//! and continuous background periodic loops across `ga-daemon`, `ga-tray`, and `ga-gateway`.

use crate::backup::list_recent_manifests;
use crate::ipc::ControlState;
use crate::jobs_loops::build_background_loops;
use chrono::{DateTime, Utc};
use ga_core::durable::{AutonomyTarget, DurableStore, JobRunRecord};
use ga_core::ledger::FlightRecorder;
use serde_json::{json, Value};
use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use uuid::Uuid;

const MAX_RESULT_JSON_BYTES: usize = 16_384;

pub use crate::jobs_view_summary::{
    describe_target_kind, format_cadence_zh, summarize_job_outcome,
};

pub fn cap_result_json(outcome: &Value) -> String {
    let raw = serde_json::to_string(outcome).unwrap_or_else(|_| "{}".into());
    if raw.len() <= MAX_RESULT_JSON_BYTES {
        return raw;
    }
    let preview: String = raw.chars().take(2000).collect();
    json!({
        "truncated": true,
        "original_bytes": raw.len(),
        "preview": preview,
    })
    .to_string()
}

#[allow(clippy::too_many_arguments)]
pub fn record_run_outcome(
    state: &ControlState,
    target_id: &str,
    kind: &str,
    trigger_source: &str,
    started_at: String,
    duration_ms: i64,
    status: &str,
    outcome: &Value,
) {
    let Ok(store) = DurableStore::open(&state.data_dir.join("control.sqlite")) else {
        return;
    };
    let rec = JobRunRecord {
        id: format!("run-{}", &Uuid::new_v4().simple().to_string()[..12]),
        target_id: target_id.to_string(),
        kind: kind.to_string(),
        trigger_source: trigger_source.to_string(),
        started_at,
        finished_at: Utc::now().to_rfc3339(),
        duration_ms: duration_ms.max(0),
        status: status.to_string(),
        summary: summarize_job_outcome(kind, status, outcome),
        result_json: cap_result_json(outcome),
    };
    let _ = store.record_job_run(&rec);
}

fn unix_to_rfc3339(ts: i64) -> Option<String> {
    if ts <= 0 {
        return None;
    }
    DateTime::<Utc>::from_timestamp(ts, 0).map(|dt| dt.to_rfc3339())
}

fn parse_result_json_value(raw: &str) -> Value {
    serde_json::from_str::<Value>(raw).unwrap_or_else(|_| json!({"raw": raw}))
}

fn run_record_to_json(r: JobRunRecord) -> Value {
    json!({
        "id": r.id,
        "target_id": r.target_id,
        "kind": r.kind,
        "trigger_source": r.trigger_source,
        "started_at": r.started_at,
        "finished_at": r.finished_at,
        "duration_ms": r.duration_ms,
        "status": r.status,
        "summary": r.summary,
        "result": parse_result_json_value(&r.result_json),
    })
}

fn read_json_file(path: &Path) -> Option<Value> {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
}

/// Supplement missing pre-v1.5.7 `job_runs` history from existing persisted artifacts or Flight Recorder.
fn fallback_runs_for_target(
    state: &ControlState,
    target_id: &str,
    kind: &str,
    needed: usize,
) -> Vec<Value> {
    let mut out = Vec::new();
    if needed == 0 {
        return out;
    }
    match kind {
        "supply_chain_guard" => {
            if let Some(sc) = read_json_file(&state.data_dir.join("supply_chain_latest.json")) {
                let ts = sc
                    .get("scanned_at_utc")
                    .or_else(|| sc.get("generated_at_utc"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let summary = summarize_job_outcome(kind, "ok", &sc);
                out.push(json!({
                    "id": "hist-supply-chain-latest",
                    "target_id": target_id,
                    "kind": kind,
                    "trigger_source": "history_fallback",
                    "started_at": ts,
                    "finished_at": ts,
                    "duration_ms": 0,
                    "status": "ok",
                    "summary": summary,
                    "result": sc,
                }));
            }
        }
        "security_rsi" => {
            if let Some(rsi) = read_json_file(&state.data_dir.join("security_rsi_latest.json")) {
                let ts = rsi
                    .get("generated_at_utc")
                    .or_else(|| rsi.get("ts_utc"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let summary = summarize_job_outcome(kind, "ok", &rsi);
                out.push(json!({
                    "id": "hist-security-rsi-latest",
                    "target_id": target_id,
                    "kind": kind,
                    "trigger_source": "history_fallback",
                    "started_at": ts,
                    "finished_at": ts,
                    "duration_ms": 0,
                    "status": "ok",
                    "summary": summary,
                    "result": rsi,
                }));
            }
        }
        "cold_backup" => {
            let dest = state.autonomy_cfg.backup_dest.clone();
            if dest.is_dir() {
                for m in list_recent_manifests(&dest, needed) {
                    let mv = serde_json::to_value(&m).unwrap_or_else(|_| json!({}));
                    out.push(json!({
                        "id": format!("hist-backup-{}", m.created_at_utc),
                        "target_id": target_id,
                        "kind": kind,
                        "trigger_source": "history_fallback",
                        "started_at": m.created_at_utc,
                        "finished_at": m.created_at_utc,
                        "duration_ms": 0,
                        "status": "backup_ok",
                        "summary": summarize_job_outcome(kind, "backup_ok", &mv),
                        "result": mv,
                    }));
                }
            }
        }
        _ => {}
    }

    if out.len() < needed {
        if let Ok(entries) = FlightRecorder::tail(&state.ledger_path, 200) {
            for e in entries.into_iter().rev() {
                if out.len() >= needed {
                    break;
                }
                if e.correlation_id == target_id {
                    out.push(json!({
                        "id": format!("hist-ledger-{}", e.seq),
                        "target_id": target_id,
                        "kind": kind,
                        "trigger_source": "history_fallback",
                        "started_at": e.timestamp_utc,
                        "finished_at": e.timestamp_utc,
                        "duration_ms": 0,
                        "status": e.event_type,
                        "summary": summarize_job_outcome(kind, &e.event_type, &e.payload),
                        "result": e.payload,
                    }));
                }
            }
        }
    }
    out.truncate(needed);
    out
}

fn collect_runs(
    state: &Arc<ControlState>,
    target_id: &str,
    kind: &str,
    limit: usize,
) -> Vec<Value> {
    let mut runs: Vec<Value> = DurableStore::open(&state.data_dir.join("control.sqlite"))
        .ok()
        .and_then(|s| s.list_job_runs(Some(target_id), limit).ok())
        .map(|list| list.into_iter().map(run_record_to_json).collect())
        .unwrap_or_default();
    if runs.len() < limit {
        let extra = fallback_runs_for_target(state, target_id, kind, limit - runs.len());
        runs.extend(extra);
    }
    runs
}

fn scheduled_target_to_json(state: &Arc<ControlState>, t: &AutonomyTarget, now: i64) -> Value {
    let cfg: Value = serde_json::from_str(&t.config_json).unwrap_or_else(|_| json!({}));
    let desc = describe_target_kind(&t.kind, &cfg);
    let next_in = if !t.enabled || t.paused_by_gate_id.is_some() {
        Value::Null
    } else if t.last_run_unix == 0 {
        json!(0)
    } else {
        json!((t.last_run_unix + t.cadence_secs - now).max(0))
    };
    let latest_run = collect_runs(state, &t.id, &t.kind, 1).into_iter().next();
    let total_runs = DurableStore::open(&state.data_dir.join("control.sqlite"))
        .ok()
        .and_then(|s| s.count_job_runs(&t.id).ok())
        .unwrap_or(0);
    json!({
        "kind_type": "scheduled",
        "id": t.id,
        "kind": t.kind,
        "title_zh": desc.title_zh,
        "title": desc.title,
        "what_it_runs_zh": desc.what_it_runs_zh,
        "what_it_runs": desc.what_it_runs,
        "script_or_module": desc.script_or_module,
        "enabled": t.enabled,
        "cadence_secs": t.cadence_secs,
        "cadence_human": format_cadence_zh(t.cadence_secs),
        "last_run_unix": t.last_run_unix,
        "last_run_utc": unix_to_rfc3339(t.last_run_unix),
        "next_run_in_secs": next_in,
        "last_status": t.last_status,
        "paused_by_gate_id": t.paused_by_gate_id,
        "recorded_runs_count": total_runs,
        "latest_run": latest_run,
    })
}

fn value_matches_query(v: &Value, q_lower: &str) -> bool {
    if q_lower.is_empty() {
        return true;
    }
    for key in ["id", "kind", "process", "title_zh", "title", "what_it_runs_zh", "what_it_runs", "cadence_human", "last_status", "status", "live_result_zh"] {
        if v.get(key)
            .and_then(|x| x.as_str())
            .is_some_and(|s| s.to_lowercase().contains(q_lower))
        {
            return true;
        }
    }
    false
}

fn query_param(query: &str, key: &str) -> Option<String> {
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            if k == key {
                return Some(url_decode(v));
            }
        }
    }
    None
}

fn url_decode(s: &str) -> String {
    let mut out = Vec::with_capacity(s.len());
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                if let Ok(hex_str) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                    if let Ok(val) = u8::from_str_radix(hex_str, 16) {
                        out.push(val);
                        i += 3;
                        continue;
                    }
                }
                out.push(bytes[i]);
                i += 1;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub fn build_jobs_overview(state: &Arc<ControlState>, query: &str) -> Value {
    let now = Utc::now().timestamp();
    let q_lower = query_param(query, "q").unwrap_or_default().trim().to_lowercase();
    let targets = DurableStore::open(&state.data_dir.join("control.sqlite"))
        .ok()
        .and_then(|s| s.list_autonomy_targets().ok())
        .unwrap_or_default();
    let include_archived = query_param(query, "include_archived")
        .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
    let archived_jobs_count = targets.iter().filter(|t| !t.enabled).count();
    let scheduled_jobs: Vec<Value> = targets
        .iter()
        .filter(|t| include_archived || t.enabled)
        .map(|t| scheduled_target_to_json(state, t, now))
        .filter(|v| value_matches_query(v, &q_lower))
        .collect();
    let background_loops: Vec<Value> = build_background_loops(state)
        .into_iter()
        .filter(|v| value_matches_query(v, &q_lower))
        .collect();

    json!({
        "updated_at": Utc::now().to_rfc3339(),
        "scheduler_paused": state.autonomy.paused.load(Ordering::SeqCst),
        "scheduler_halted": state.halted.load(Ordering::SeqCst),
        "cycles_completed": state.autonomy.cycles_completed.load(Ordering::SeqCst),
        "scheduled_count": scheduled_jobs.len(),
        "archived_jobs_count": archived_jobs_count,
        "loops_count": background_loops.len(),
        "scheduled_jobs": scheduled_jobs,
        "background_loops": background_loops,
    })
}

pub fn build_job_detail(state: &Arc<ControlState>, id: &str, limit: usize) -> Option<Value> {
    let now = Utc::now().timestamp();
    let cap = limit.clamp(1, 30);
    if let Ok(store) = DurableStore::open(&state.data_dir.join("control.sqlite")) {
        if let Ok(targets) = store.list_autonomy_targets() {
            if let Some(t) = targets.into_iter().find(|x| x.id == id) {
                let mut detail = scheduled_target_to_json(state, &t, now);
                let cfg: Value = serde_json::from_str(&t.config_json).unwrap_or_else(|_| json!({}));
                let runs = collect_runs(state, &t.id, &t.kind, cap);
                if let Some(obj) = detail.as_object_mut() {
                    obj.insert("config".into(), cfg);
                    obj.insert("runs".into(), json!(runs));
                }
                return Some(detail);
            }
        }
    }
    build_background_loops(state)
        .into_iter()
        .find(|l| l.get("id").and_then(|v| v.as_str()) == Some(id))
        .map(|mut l| {
            if let Some(obj) = l.as_object_mut() {
                obj.insert("config".into(), json!({}));
                obj.insert("runs".into(), json!([]));
            }
            l
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn summarizes_formats_and_builds_overview_and_detail() {
        assert_eq!(format_cadence_zh(1800), "每 30 分钟");
        assert_eq!(format_cadence_zh(86400), "每天");
        assert_eq!(format_cadence_zh(604800), "每周");
        let s = summarize_job_outcome(
            "cold_backup",
            "backup_ok",
            &json!({"file_count": 6, "encrypted_bytes": 19994}),
        );
        assert!(s.contains("6") && s.contains("19994"));

        let dir = std::env::temp_dir().join(format!("ga-jobs-view-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let db = dir.join("control.sqlite");
        let _ = std::fs::remove_file(&db);
        let state = Arc::new(ControlState::new(Path::new("."), &dir));
        let store = DurableStore::open(&db).unwrap();
        store
            .upsert_autonomy_target("daily-cold-backup", "cold_backup", "{}", true, 86_400)
            .unwrap();
        store
            .upsert_autonomy_target("ca-ts-machine-b", "machine_b_health", "{}", false, 1800)
            .unwrap();
        record_run_outcome(
            &state,
            "daily-cold-backup",
            "cold_backup",
            "manual",
            Utc::now().to_rfc3339(),
            42,
            "backup_ok",
            &json!({"file_count": 6, "encrypted_bytes": 1234}),
        );

        let ov_all = build_jobs_overview(&state, "");
        assert_eq!(ov_all["scheduled_count"].as_u64(), Some(1));
        assert_eq!(ov_all["archived_jobs_count"].as_u64(), Some(1));
        let ov_with_arch = build_jobs_overview(&state, "include_archived=1");
        assert_eq!(ov_with_arch["scheduled_count"].as_u64(), Some(2));
        let ov = build_jobs_overview(&state, "q=%E5%A4%87%E4%BB%BD");
        assert_eq!(ov["scheduled_count"].as_u64(), Some(1));
        let det = build_job_detail(&state, "daily-cold-backup", 5).expect("detail");
        let runs = det["runs"].as_array().unwrap();
        assert!(!runs.is_empty());
        assert_eq!(runs[0]["trigger_source"].as_str(), Some("manual"));
        assert!(det["what_it_runs_zh"].as_str().unwrap().contains("AES-256-GCM"));
        let loop_det = build_job_detail(&state, "loop-aegis-clipboard", 5).expect("loop detail");
        assert_eq!(loop_det["kind_type"].as_str(), Some("loop"));
        let _ = std::fs::remove_dir_all(&PathBuf::from(&dir));
    }
}
