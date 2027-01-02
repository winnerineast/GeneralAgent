//! Native loopback `llama-server.exe` OpenAI-compatible HTTP adapter (v2.23).
//! Enforces loopback-only endpoints, `cache_prompt: true` with zero volatile headers,
//! and optional JSON Schema / GBNF grammar constrained decoding.

use crate::model_adapter::{AdapterError, AgyUsage, ModelCallResult, ProviderKind, ProviderSpec};
use serde_json::{json, Value};
use std::env;
use std::time::{Duration, Instant};

pub const DEFAULT_LLAMA_SERVER_URL: &str = "http://127.0.0.1:8081";

/// Validate that a `llama-server` URL points strictly to a loopback host (fail-closed).
pub fn validate_loopback_llama_url(raw: &str) -> Result<String, AdapterError> {
    let trimmed = raw.trim().trim_end_matches('/');
    let rest = trimmed
        .strip_prefix("http://")
        .ok_or_else(|| AdapterError::ProviderStatus(format!("llama-server URL must use http:// loopback: {trimmed}")))?;
    let host_port = rest.split('/').next().unwrap_or("");
    let host = if let Some(ipv6) = host_port.strip_prefix('[') {
        ipv6.split(']').next().unwrap_or("")
    } else {
        host_port.split(':').next().unwrap_or("")
    };
    let lc = host.to_ascii_lowercase();
    if lc != "127.0.0.1" && lc != "localhost" && lc != "::1" {
        return Err(AdapterError::ProviderStatus(format!(
            "blocked non-loopback llama-server host '{host}'"
        )));
    }
    Ok(trimmed.to_string())
}

pub fn resolve_llama_server_url() -> Result<String, AdapterError> {
    let raw = env::var("GA_LLAMA_SERVER_URL").unwrap_or_else(|_| DEFAULT_LLAMA_SERVER_URL.to_string());
    validate_loopback_llama_url(&raw)
}

/// Fast health probe against `<base_url>/health` (no side effects).
#[allow(dead_code)]
pub fn check_llama_server_health(base_url: &str) -> bool {
    let Ok(clean) = validate_loopback_llama_url(base_url) else {
        return false;
    };
    let agent = ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(2))
        .build();
    match agent.get(&format!("{clean}/health")).call() {
        Ok(resp) => resp.status() == 200,
        Err(_) => false,
    }
}

/// Build OpenAI-compatible `/v1/chat/completions` payload keeping KV prefix stable (`cache_prompt: true`).
pub fn build_llama_chat_payload(
    model: Option<&str>,
    system_prefix: Option<&str>,
    user_prompt: &str,
    json_schema: Option<&Value>,
    grammar: Option<&str>,
    temperature: f64,
    max_tokens: u64,
) -> Value {
    let mut messages = Vec::new();
    if let Some(sys) = system_prefix.filter(|s| !s.is_empty()) {
        messages.push(json!({"role": "system", "content": sys}));
    }
    messages.push(json!({"role": "user", "content": user_prompt}));

    let mut body = json!({
        "messages": messages,
        "stream": false,
        "cache_prompt": true,
        "temperature": temperature.clamp(0.0, 2.0),
        "max_tokens": max_tokens.clamp(64, 16_384),
    });
    if let Some(m) = model.filter(|s| !s.trim().is_empty()) {
        body["model"] = json!(m.trim());
    }
    if let Some(g) = grammar.filter(|s| !s.trim().is_empty()) {
        body["grammar"] = json!(g);
    } else if let Some(schema) = json_schema {
        if schema.is_object() {
            body["response_format"] = json!({
                "type": "json_schema",
                "json_schema": {
                    "name": "ga_structured_output",
                    "strict": true,
                    "schema": schema,
                }
            });
        }
    }
    body
}

/// Invoke local `llama-server` `/v1/chat/completions` with zero volatile attribution headers.
pub fn invoke_llama_server_http(
    spec: &ProviderSpec,
    prompt: &str,
    json_schema: &Value,
) -> Result<ModelCallResult, AdapterError> {
    let base_url = resolve_llama_server_url()?;
    let url = format!("{base_url}/v1/chat/completions");
    let schema_opt = if json_schema.is_object() && !json_schema.as_object().map(|m| m.is_empty()).unwrap_or(true) {
        Some(json_schema)
    } else {
        None
    };
    let payload = build_llama_chat_payload(
        spec.model.as_deref(),
        None,
        prompt,
        schema_opt,
        None,
        0.1,
        4_096,
    );
    let agent = ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(spec.timeout_secs.max(15)))
        .build();
    let started = Instant::now();
    let resp = agent
        .post(&url)
        .set("Content-Type", "application/json")
        .send_json(payload)
        .map_err(|e| AdapterError::ProviderStatus(format!("llama-server HTTP failed: {e}")))?;
    let val: Value = resp
        .into_json()
        .map_err(|e| AdapterError::InvalidEnvelope(e.to_string()))?;
    let raw_content = val
        .pointer("/choices/0/message/content")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let cut = crate::lane_c::apply_thinking_and_loop_cutoff(&raw_content, 2_048);
    let structured = crate::lane_c::repair_json_response(&cut.text)
        .unwrap_or_else(|_| json!({"reply": cut.text.trim()}));
    let usage = val.get("usage").map(|u| AgyUsage {
        input_tokens: u.get("prompt_tokens").and_then(|v| v.as_u64()),
        output_tokens: u.get("completion_tokens").and_then(|v| v.as_u64()),
        thinking_tokens: None,
        cache_read_tokens: u.pointer("/prompt_tokens_details/cached_tokens").and_then(|v| v.as_u64()),
        total_tokens: u.get("total_tokens").and_then(|v| v.as_u64()),
    });
    Ok(ModelCallResult {
        provider: ProviderKind::LlamaServerHttp,
        conversation_id: None,
        structured_output: structured,
        raw_response: cut.text,
        duration_seconds: Some(started.elapsed().as_secs_f64()),
        usage,
    })
}

/// Raw text completion helper for Map-worker code slicing / Search-and-Replace patching.
#[allow(dead_code)]
pub fn invoke_llama_server_text(
    base_url: &str,
    system_prefix: &str,
    user_prompt: &str,
    grammar: Option<&str>,
    temperature: f64,
    max_tokens: u64,
    timeout_secs: u64,
) -> Result<(String, Value), AdapterError> {
    let clean = validate_loopback_llama_url(base_url)?;
    let payload = build_llama_chat_payload(
        None,
        Some(system_prefix),
        user_prompt,
        None,
        grammar,
        temperature,
        max_tokens,
    );
    let agent = ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(timeout_secs.max(15)))
        .build();
    let resp = agent
        .post(&format!("{clean}/v1/chat/completions"))
        .set("Content-Type", "application/json")
        .send_json(payload)
        .map_err(|e| AdapterError::ProviderStatus(format!("llama-server text HTTP failed: {e}")))?;
    let val: Value = resp
        .into_json()
        .map_err(|e| AdapterError::InvalidEnvelope(e.to_string()))?;
    let text = val
        .pointer("/choices/0/message/content")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let stats = val.get("timings").cloned().unwrap_or_else(|| val.get("usage").cloned().unwrap_or(Value::Null));
    Ok((text, stats))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    #[test]
    fn loopback_validation_blocks_remote_hosts() {
        assert!(validate_loopback_llama_url("http://127.0.0.1:8081/").is_ok());
        assert!(validate_loopback_llama_url("http://localhost:8081").is_ok());
        assert!(validate_loopback_llama_url("http://[::1]:8081").is_ok());
        assert!(validate_loopback_llama_url("http://192.168.1.5:8081").is_err());
        assert!(validate_loopback_llama_url("https://api.example.com").is_err());
        assert!(validate_loopback_llama_url("http://127.0.0.1.evil.com:8081").is_err());
    }

    #[test]
    fn chat_payload_enables_cache_prompt_and_grammar_or_schema() {
        let schema = json!({"type": "object", "properties": {"ok": {"type": "boolean"}}});
        let p_schema = build_llama_chat_payload(Some("qwen3-coder"), Some("SYS"), "USER", Some(&schema), None, 0.1, 2048);
        assert_eq!(p_schema["cache_prompt"], json!(true));
        assert_eq!(p_schema["response_format"]["type"], json!("json_schema"));
        assert_eq!(p_schema["messages"][0]["role"], json!("system"));

        let p_gbnf = build_llama_chat_payload(None, None, "USER", Some(&schema), Some("root ::= \"ok\""), 0.2, 1024);
        assert_eq!(p_gbnf["grammar"], json!("root ::= \"ok\""));
        assert!(p_gbnf.get("response_format").is_none());
    }

    #[test]
    fn mock_llama_server_roundtrip_parses_structured_output_and_usage() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            if let Ok((mut sock, _)) = listener.accept() {
                let mut buf = [0u8; 4096];
                let _ = sock.read(&mut buf);
                let body = r#"{"choices":[{"message":{"content":"{\"answer\":\"ok\",\"confidence\":0.95}"}}],"usage":{"prompt_tokens":120,"completion_tokens":12,"total_tokens":132,"prompt_tokens_details":{"cached_tokens":96}}}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes());
                let _ = sock.flush();
                std::thread::sleep(Duration::from_millis(30));
            }
        });
        env::set_var("GA_LLAMA_SERVER_URL", format!("http://{addr}"));
        let spec = ProviderSpec {
            kind: ProviderKind::LlamaServerHttp,
            model: Some("qwen3-coder-30b-a3b".into()),
            effort: None,
            timeout_secs: 10,
        };
        let res = invoke_llama_server_http(&spec, "test", &json!({"type": "object"})).unwrap();
        env::remove_var("GA_LLAMA_SERVER_URL");
        let _ = handle.join();
        assert_eq!(res.provider, ProviderKind::LlamaServerHttp);
        assert_eq!(res.structured_output["answer"], json!("ok"));
        assert_eq!(res.usage.unwrap().cache_read_tokens, Some(96));
    }
}
