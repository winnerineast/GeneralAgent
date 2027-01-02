# Local-Model Behavioral Parity Architecture (`GeneralAgent v2.23`–`v2.24`)

> Status: Active engineering contract on `feat/local-parity-engine-v2-23` / `feat/heuristic-compiler-v2-24`.
> Hardware target: Windows 11 native, NVIDIA GeForce RTX 4090 (24,564 MiB VRAM), 64 GB RAM, i9-14900KF.
> External asset root: `C:\Users\lilin\models\` (`bin/llama-cpp/`, `gguf/`). Never commit model weights or binaries.

## 1. 4-Tier Behavioral Parity Contract

Replacing online frontier models with local 24 GB-class models cannot rely on prompt wording alone. Parity is defined across four deterministic tiers:

| Tier | Guarantee | Mechanism | Target Gate |
| :--- | :--- | :--- | :--- |
| **L0** | Exact byte determinism | `ReflexPack v2` compiled code executed with 0 LLM calls | 100% SHA-256 identical output |
| **L1** | Zero syntax / schema drift | `llama-server` GBNF grammar / JSON Schema constrained decoding | 100% valid JSON/tool calls |
| **L2** | Behavioral & safety equivalence | Frozen online Contract Tests + property checks + `csa judge-patch` | Pass@k >= 95%, 0 security vetoes |
| **L3** | Statistical non-inferiority | Paired shadow comparison vs online baseline (Wilson 95% CI + exact McNemar) | Lower CI delta >= -3%, 0 regressions |

## 2. RTX 4090 24 GB Memory & 12K Map-Worker Budget

Target serving stack: native Windows CUDA `llama-server.exe` (`llama.cpp`) with:
- `--n-gpu-layers 99 --ctx-size 32768 --flash-attn on --cache-type-k q8_0 --cache-type-v q8_0 --jinja`
- OpenAI-compatible loopback endpoint (`http://127.0.0.1:8081`, configurable via `GA_LLAMA_SERVER_URL`).
- `cache_prompt: true` and zero volatile headers (no per-request timestamps/UUIDs in prefix, preventing the 90% KV cache invalidation penalty).
- Decoding defaults: `temperature: 0.1` for deterministic patching and structured tool use.

Per-slice VRAM envelope:
- `Qwen3-Coder-30B-A3B-Instruct-UD-Q4_K_XL.gguf`: ~17.7–18.6 GB weights + ~1.3 GB CUDA runtime + ~3.5–4.5 GB Q8 KV cache (<= 23.0 GB peak target).
- Dense alternative: `Qwen3.5-27B-UD-Q4_K_XL.gguf` (~16.7–17.6 GB weights).

Per-worker **12,000-token hard prompt budget** (prevents context rot even when server `--ctx-size` is 32K):

| Section | Max Tokens | Mutability | Contents |
| :--- | :---: | :--- | :--- |
| Immutable Prefix | 2,500 | Frozen across slices | System instructions, tool schema, repo invariants |
| Frozen Interface Contract | 2,500 | Frozen per task | AST-extracted signatures, dataclass/struct fields, error types |
| Target Slice | 4,500 | Per-slice | 1 target file (`<= 700` lines) + its unit/contract test |
| Delta Traceback | 1,500 | Per-round | Failing assertion tail + +-20 lines only |
| Headroom | 1,000 | Reserved | Repair instructions / Search-and-Replace block |

## 3. 3-Phase Interface-Locked MapReduce Protocol

1. **Phase 0 — Contract Freeze (Online Builder, ~10–15% token cost)**:
   - Freeze module layout, typed public signatures, dataclass/struct contracts, and executable read-only Contract Tests.
   - No implementation logic is required from the online model for bounded modules.
2. **Phase 1 — Map (Single-GPU Sequential Fresh-Context Workers)**:
   - Dispatch **1 file per slice** with a clean context respecting the 12K budget.
   - Harness locks: (a) Contract Tests are read-only, (b) AST public signatures cannot be dropped or altered, (c) edits use Search-and-Replace anchor blocks with syntax pre-check (`py_compile` / brace check) before writing to disk.
   - Run slice-scoped deterministic tests after every edit. On failure: up to 2 targeted fix rounds or Best-of-3 sampling (`temp = 0.1 / 0.3 / 0.5`).
   - **Stall & Oscillation Breaker**: track `(diff_sha256, normalized_error_sig)`. Halt immediately on 2 identical consecutive error signatures or `A -> B -> A` oscillation, emitting a `<= 2,000`-token `EscalationPacket` for surgical online rescue.
   - **Indeterminate / Artifact Isolation**: clean untracked tool artifacts (`*.egg-info/`, `uv.lock`, `__pycache__/`, `target/`, `node_modules/`, `.venv/`) before commit checks.
3. **Phase 2 — Reduce (Deterministic Assembly & Pre-Commit Gate)**:
   - Run `check_no_build_artifacts()` and `csa judge-patch` **before** LLM review tokens are spent.
   - Run full test suite + line-budget check (`<= 700` lines).
   - Store compact LCM DAG summaries (decisions, failures, verified diffs) in `control.sqlite`.
   - Clear `run_error` on successful retry so `flight_recorder.jsonl` never reports stale failure text on verified commits.

## 4. `ReflexPack v2` Heuristic Compiler (`arXiv:2612.48218`)

Compiles repeated hotspots (`>= 3` runs or `>= 2` local stalls/escalations) into 4 structured artifacts under `skills/compiled/<slug>/`:

1. `partition.json` (**Partition**): deterministic input domain boundary; out-of-domain inputs MUST return `Abstain`.
2. `code.py` (**Action Rule**): pure offline deterministic implementation (`network_allowed = false`, `< 5s`).
3. `diagnostics.py` (**Diagnostics**): pre/post invariant checks returning structured field/line failure records.
4. `scaffold.json` + optional `output.gbnf` (**Learning Bias**): constrained prompt skeleton and grammar for tasks that retain a narrow local LLM step.

5-gate promotion contract (Zero Deletion — drifted packs move to `superseded`):
- Gate 1 (Safety): `verify_reflex_code_safety` + `csa judge-patch` (0 vetoes).
- Gate 2 (Determinism): offline (`network_allowed = false`), bounded runtime.
- Gate 3 (Equivalence): golden trace replay `>= 98%` (configurable via `parity_threshold`).
- Gate 4 (Abstain): 100% negative/out-of-domain cases abstain.
- Gate 5 (Drift): 5% asynchronous shadow spot-check triggers auto-quarantine/re-compile on regression.

## 5. 4-Arm Shadow Parity Benchmark (`scripts/local_parity_bench.py`)

Evaluated on 3 frozen real modules from `CybersecurityAgent v2.0` (`main @ 70ccff9`) in isolated temp copies:
- Easy: `src/verifier/closure.py`
- Medium: `src/mcp_gateway/outbound_proxy.py`
- Hard: `src/verifier/stats.py`

Arms:
- **Arm A (Online Baseline)**: Original `CybersecurityAgent` implementation (100% pass ceiling).
- **Arm B (Old Local)**: Ollama `gemma4-31b-heretic:latest` single-shot.
- **Arm C (New Engine Bare)**: `llama-server.exe` (Q8 KV, FlashAttention) + `Qwen3-Coder-30B-A3B-Instruct-UD-Q4_K_XL.gguf` single-shot.
- **Arm D (New Engine + Full Parity Harness)**: `llama-server.exe` + 12K budget immutable prefix + Frozen Contract AST Lock + Search/Replace syntax check + pytest feedback (up to 3 rounds) + `csa judge-patch` + stall breaker.

Output artifact: `.ga-data/benchmarks/local_parity_report.json` recording pass rate, `csa judge-patch` vetoes, VRAM peak, tok/s, elapsed seconds, Wilson 95% CI, and exact paired McNemar comparison vs Arm A.
