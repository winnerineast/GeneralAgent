//! Deterministic MapReduce Contract-Lock, Build-Artifact Guard, Stall Breaker,
//! and pre-commit `csa judge-patch` gate for Project Delivery Loop (v2.23).

use crate::ecosystem_topology::{host_home_dir, load_or_seed_topology};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::Command;

pub const DEFAULT_MAP_BUDGET_TOKENS: usize = 12_000;
const CHARS_PER_TOKEN: usize = 4;
const PREFIX_MAX_CHARS: usize = 2_500 * CHARS_PER_TOKEN;
const SIGNATURES_MAX_CHARS: usize = 2_500 * CHARS_PER_TOKEN;
const SLICE_MAX_CHARS: usize = 4_500 * CHARS_PER_TOKEN;
const TRACEBACK_MAX_CHARS: usize = 1_500 * CHARS_PER_TOKEN;

const FORBIDDEN_ARTIFACT_SEGMENTS: &[&str] = &[
    "__pycache__",
    "node_modules",
    ".venv",
    "target",
    ".pytest_cache",
    ".mypy_cache",
    ".ruff_cache",
];

const FORBIDDEN_ARTIFACT_SUFFIXES: &[&str] = &[".pyc", ".pyo", ".egg-info", "uv.lock"];

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MapSliceSpec {
    pub slice_id: String,
    pub target_file: String,
    pub test_file: String,
    pub frozen_signatures: String,
    pub contract_summary: String,
    #[serde(default)]
    pub locked_symbols: Vec<String>,
    #[serde(default = "default_budget")]
    pub max_prompt_tokens: usize,
}

fn default_budget() -> usize {
    DEFAULT_MAP_BUDGET_TOKENS
}

#[allow(dead_code)]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EscalationPacket {
    pub slice_id: String,
    pub target_file: String,
    pub reason: String,
    pub error_signature: String,
    pub diff_hashes: Vec<String>,
    pub compact_context: String,
}

#[allow(dead_code)]
#[derive(Debug, Default)]
pub struct StallBreaker {
    seen_diffs: Vec<String>,
    last_error_sig: String,
    consecutive_same_error: usize,
}

#[allow(dead_code)]
impl StallBreaker {
    pub fn record_round(&mut self, diff_text: &str, error_text: &str) -> Option<String> {
        let mut h = Sha256::new();
        h.update(diff_text.as_bytes());
        let diff_hash = format!("{:x}", h.finalize())[..12].to_string();
        let err_sig = normalize_error_signature(error_text);

        if self.seen_diffs.len() >= 2 && self.seen_diffs[self.seen_diffs.len() - 2] == diff_hash && self.seen_diffs.last() != Some(&diff_hash) {
            self.seen_diffs.push(diff_hash);
            return Some("patch_oscillation_aba".into());
        }
        self.seen_diffs.push(diff_hash);

        if !err_sig.is_empty() && err_sig == self.last_error_sig {
            self.consecutive_same_error += 1;
        } else {
            self.last_error_sig = err_sig;
            self.consecutive_same_error = if self.last_error_sig.is_empty() { 0 } else { 1 };
        }
        if self.consecutive_same_error >= 2 {
            return Some("repeated_identical_error".into());
        }
        None
    }

    pub fn build_escalation(&self, slice: &MapSliceSpec, reason: &str, error_tail: &str) -> EscalationPacket {
        let compact = truncate_ascii_safe(
            &format!(
                "Contract: {}\nLocked symbols: {}\nLast error:\n{}",
                slice.contract_summary,
                slice.locked_symbols.join(", "),
                error_tail
            ),
            2_000 * CHARS_PER_TOKEN,
        );
        EscalationPacket {
            slice_id: slice.slice_id.clone(),
            target_file: slice.target_file.clone(),
            reason: reason.to_string(),
            error_signature: self.last_error_sig.clone(),
            diff_hashes: self.seen_diffs.clone(),
            compact_context: compact,
        }
    }
}

#[allow(dead_code)]
pub fn normalize_error_signature(raw: &str) -> String {
    raw.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && (l.contains("Error") || l.contains("FAILED") || l.contains("assert ") || l.contains("error[")))
        .take(3)
        .collect::<Vec<_>>()
        .join(" | ")
        .chars()
        .take(240)
        .collect()
}

fn truncate_ascii_safe(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max_chars).collect();
    out.push_str("\n...[truncated]");
    out
}

/// Fail-closed check blocking untracked or modified build/tool artifacts from `git add -A`.
pub fn check_no_build_artifacts(wt_dir: &Path) -> Result<(), String> {
    let out = crate::no_window(&mut Command::new("git"))
        .arg("-C")
        .arg(wt_dir)
        .args(["status", "--porcelain", "-uall"])
        .output()
        .map_err(|e| format!("git status failed: {e}"))?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
    }
    let listing = String::from_utf8_lossy(&out.stdout);
    let mut offenders = Vec::new();
    for line in listing.lines() {
        if line.len() < 4 {
            continue;
        }
        let path_part = line[3..].trim().trim_matches('"');
        let rel = path_part.split(" -> ").last().unwrap_or(path_part).replace('\\', "/");
        if is_build_artifact_path(&rel) {
            offenders.push(rel);
        }
    }
    if offenders.is_empty() {
        Ok(())
    } else {
        offenders.truncate(12);
        Err(format!("blocked build/tool artifacts in worktree: {}", offenders.join(", ")))
    }
}

pub fn is_build_artifact_path(rel_posix: &str) -> bool {
    let lc = rel_posix.to_ascii_lowercase();
    for seg in lc.split('/') {
        if FORBIDDEN_ARTIFACT_SEGMENTS.contains(&seg) || seg.ends_with(".egg-info") {
            return true;
        }
    }
    FORBIDDEN_ARTIFACT_SUFFIXES.iter().any(|suf| lc.ends_with(suf))
}

/// Discover local `CybersecurityAgent` root (if installed) for deterministic `csa judge-patch`.
pub fn discover_csa_root(data_dir: &Path, repo_root: &Path) -> Option<PathBuf> {
    let topo_candidate = load_or_seed_topology(data_dir, repo_root)
        .ok()
        .and_then(|t| {
            t.find_repo("cybersecurityagent")
                .and_then(|r| r.local_root.as_deref())
                .map(PathBuf::from)
        })
        .filter(|p| p.join("src").join("csa_cli").join("judge_adapter.py").is_file());
    if topo_candidate.is_some() {
        return topo_candidate;
    }
    let home_csa = host_home_dir().join("CybersecurityAgent");
    if home_csa.join("src").join("csa_cli").join("judge_adapter.py").is_file() {
        Some(home_csa)
    } else {
        None
    }
}

/// Run deterministic zero-network `csa judge-patch` on changed worktree files before LLM review.
pub fn run_csa_precommit_gate(data_dir: &Path, repo_root: &Path, wt_dir: &Path) -> Result<Value, String> {
    let Some(csa_root) = discover_csa_root(data_dir, repo_root) else {
        return Ok(json!({"invoked": false, "reason": "csa_not_installed"}));
    };
    let status_out = crate::no_window(&mut Command::new("git"))
        .arg("-C")
        .arg(wt_dir)
        .args(["status", "--porcelain", "-uall"])
        .output()
        .map_err(|e| format!("git status for csa gate failed: {e}"))?;
    if !status_out.status.success() {
        return Err("git status failed during csa pre-commit gate".into());
    }
    let mut files: Vec<PathBuf> = Vec::new();
    let mut seen: HashSet<PathBuf> = HashSet::new();
    for line in String::from_utf8_lossy(&status_out.stdout).lines() {
        if line.len() < 4 || line.starts_with('D') || line.starts_with(" D") {
            continue;
        }
        let raw = line[3..].trim().trim_matches('"');
        let rel = raw.split(" -> ").last().unwrap_or(raw);
        let full = wt_dir.join(rel);
        if full.is_file() && seen.insert(full.clone()) {
            let ext = full.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
            if matches!(ext.as_str(), "py" | "rs" | "ts" | "js" | "go" | "yaml" | "yml" | "toml" | "json" | "md" | "sh" | "ps1") {
                files.push(full);
            }
        }
        if files.len() >= 24 {
            break;
        }
    }
    if files.is_empty() {
        return Ok(json!({"invoked": false, "reason": "no_scannable_files"}));
    }

    let mut cmd = Command::new("python");
    crate::no_window(&mut cmd);
    cmd.env("PYTHONPATH", csa_root.join("src"))
        .env("PYTHONUTF8", "1")
        .args(["-X", "utf8", "-m", "csa_cli", "judge-patch", "--compact"]);
    for f in &files {
        cmd.arg("--file").arg(f);
    }
    let out = cmd.output().map_err(|e| format!("spawn csa judge-patch failed: {e}"))?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    let parsed: Value = serde_json::from_str(stdout.trim())
        .map_err(|e| format!("csa judge-patch invalid JSON (exit {:?}): {e}", out.status.code()))?;
    let veto = parsed.get("veto").and_then(|v| v.as_bool()).unwrap_or(false)
        || parsed.get("passed").and_then(|v| v.as_bool()) == Some(false);
    if veto {
        let findings: Vec<String> = parsed
            .get("findings")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .take(5)
                    .map(|f| {
                        format!(
                            "{}: {} ({})",
                            f.get("rule_id").and_then(|v| v.as_str()).unwrap_or("RULE"),
                            f.get("title").and_then(|v| v.as_str()).unwrap_or("finding"),
                            f.get("evidence").and_then(|v| v.as_str()).unwrap_or("redacted")
                        )
                    })
                    .collect()
            })
            .unwrap_or_default();
        return Err(format!(
            "csa judge-patch vetoed commit: {}",
            if findings.is_empty() { "blocked".into() } else { findings.join("; ") }
        ));
    }
    Ok(json!({"invoked": true, "passed": true, "files_scanned": files.len()}))
}

/// Immutable KV-cache-friendly system prefix for single-slice local Map workers.
#[allow(dead_code)]
pub fn immutable_map_worker_prefix() -> &'static str {
    "You are a precision coding worker operating inside an interface-locked MapReduce slice.\n\
Rules:\n\
1. Edit ONLY the assigned target file. Never modify locked contract test files.\n\
2. Preserve all frozen public function signatures, class names, and field names.\n\
3. Output ONLY Search/Replace blocks using exact markers:\n\
<<<<<<< SEARCH\n<exact existing text>\n=======\n<replacement text>\n>>>>>>> REPLACE\n\
4. Strictly English code/comments, zero hardcoded secrets, zero network calls."
}

/// Assemble a budgeted (<= 12K tokens) prompt pair `(system_prefix, user_prompt)`.
#[allow(dead_code)]
pub fn build_map_slice_prompt(
    slice: &MapSliceSpec,
    target_content: &str,
    delta_traceback: &str,
) -> (String, String) {
    let sys = truncate_ascii_safe(immutable_map_worker_prefix(), PREFIX_MAX_CHARS);
    let sigs = truncate_ascii_safe(&slice.frozen_signatures, SIGNATURES_MAX_CHARS);
    let body = truncate_ascii_safe(target_content, SLICE_MAX_CHARS);
    let mut parts = vec![
        format!("Slice ID: {}\nTarget File: {}\nContract Summary:\n{}", slice.slice_id, slice.target_file, slice.contract_summary),
        format!("Frozen Interface Signatures:\n{sigs}"),
        format!("Current Target File ({}):\n```\n{body}\n```", slice.target_file),
    ];
    if !delta_traceback.trim().is_empty() {
        parts.push(format!(
            "Delta Failure Traceback:\n{}",
            truncate_ascii_safe(delta_traceback, TRACEBACK_MAX_CHARS)
        ));
    }
    let user = parts.join("\n\n");
    let max_chars = slice.max_prompt_tokens.min(DEFAULT_MAP_BUDGET_TOKENS) * CHARS_PER_TOKEN;
    (sys, truncate_ascii_safe(&user, max_chars))
}

/// Verify locked public symbols remain defined inside a target file after Map edits.
#[allow(dead_code)]
pub fn verify_contract_signatures_preserved(
    target_content: &str,
    locked_symbols: &[String],
) -> Result<(), Vec<String>> {
    let missing: Vec<String> = locked_symbols
        .iter()
        .filter(|sym| {
            let s = sym.trim();
            if s.is_empty() {
                return false;
            }
            let patterns = [
                format!("def {s}("),
                format!("async def {s}("),
                format!("class {s}"),
                format!("fn {s}("),
                format!("pub fn {s}("),
                format!("struct {s}"),
            ];
            !patterns.iter().any(|p| target_content.contains(p))
        })
        .cloned()
        .collect();
    if missing.is_empty() {
        Ok(())
    } else {
        Err(missing)
    }
}

/// Apply strict `<<<<<<< SEARCH / ======= / >>>>>>> REPLACE` blocks with unique match enforcement.
#[allow(dead_code)]
pub fn apply_search_replace_blocks(original: &str, model_output: &str) -> Result<String, String> {
    let mut current = original.to_string();
    let mut cursor = model_output;
    let mut applied = 0usize;
    while let Some(s_idx) = cursor.find("<<<<<<< SEARCH\n") {
        let after_s = &cursor[s_idx + "<<<<<<< SEARCH\n".len()..];
        let eq_idx = after_s.find("\n=======\n").ok_or("missing ======= marker")?;
        let search_block = &after_s[..eq_idx];
        let after_eq = &after_s[eq_idx + "\n=======\n".len()..];
        let end_idx = after_eq.find("\n>>>>>>> REPLACE").ok_or("missing >>>>>>> REPLACE marker")?;
        let replace_block = &after_eq[..end_idx];

        let count = current.matches(search_block).count();
        if count == 0 {
            return Err(format!("SEARCH block not found in target file (applied {applied})"));
        }
        if count > 1 {
            return Err(format!("SEARCH block matched {count} times; must be unique"));
        }
        current = current.replacen(search_block, replace_block, 1);
        applied += 1;
        cursor = &after_eq[end_idx + "\n>>>>>>> REPLACE".len()..];
    }
    if applied == 0 {
        return Err("no valid SEARCH/REPLACE blocks found in model output".into());
    }
    Ok(current)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_artifact_path_detector_catches_common_tool_junk() {
        assert!(is_build_artifact_path("src/cybersecurity_agent.egg-info/PKG-INFO"));
        assert!(is_build_artifact_path("uv.lock"));
        assert!(is_build_artifact_path("src/__pycache__/mod.cpython-312.pyc"));
        assert!(is_build_artifact_path("target/release/ga-daemon.exe"));
        assert!(!is_build_artifact_path("src/csa_core/scope_gate.py"));
        assert!(!is_build_artifact_path("tests/test_scope.py"));
    }

    #[test]
    fn stall_breaker_detects_repeated_error_and_aba_oscillation() {
        let mut br = StallBreaker::default();
        assert!(br.record_round("diff-a", "AssertionError: x == 1").is_none());
        assert_eq!(br.record_round("diff-b", "AssertionError: x == 1").as_deref(), Some("repeated_identical_error"));

        let mut osc = StallBreaker::default();
        assert!(osc.record_round("diff-1", "ValueError: a").is_none());
        assert!(osc.record_round("diff-2", "TypeError: b").is_none());
        assert_eq!(osc.record_round("diff-1", "ValueError: c").as_deref(), Some("patch_oscillation_aba"));
    }

    #[test]
    fn map_slice_prompt_is_kv_prefix_stable_and_bounded() {
        let slice = MapSliceSpec {
            slice_id: "s1".into(),
            target_file: "src/foo.py".into(),
            test_file: "tests/test_foo.py".into(),
            frozen_signatures: "def compute(x: int) -> int: ...".into(),
            contract_summary: "Return doubled value".into(),
            locked_symbols: vec!["compute".into()],
            max_prompt_tokens: 12_000,
        };
        let (p1, u1) = build_map_slice_prompt(&slice, "def compute(x: int) -> int:\n    pass\n", "");
        let (p2, u2) = build_map_slice_prompt(&slice, "def compute(x: int) -> int:\n    return 0\n", "AssertionError: 0 != 4");
        assert_eq!(p1, p2, "system prefix must be byte-identical for KV cache reuse");
        assert!(u1.len() <= 12_000 * 4 + 32);
        assert!(u2.contains("Delta Failure Traceback"));
    }

    #[test]
    fn contract_lock_and_search_replace_enforce_invariants() {
        let orig = "def compute(x: int) -> int:\n    raise NotImplementedError\n";
        let out = "<<<<<<< SEARCH\n    raise NotImplementedError\n=======\n    return x * 2\n>>>>>>> REPLACE\n";
        let updated = apply_search_replace_blocks(orig, out).unwrap();
        assert!(updated.contains("return x * 2"));
        assert!(verify_contract_signatures_preserved(&updated, &["compute".into()]).is_ok());
        assert!(verify_contract_signatures_preserved("def other(): pass", &["compute".into()]).is_err());
        assert!(apply_search_replace_blocks(orig, "no markers").is_err());
    }
}
