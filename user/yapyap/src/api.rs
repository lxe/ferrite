//! OpenAI / yapyap-server / whisperd transcription HTTP + SSE client via `curl`.

use crate::config::runtime_dir;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};
use std::time::Instant;

fn escape_curl_val(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' | '\r' => out.push(' '),
            _ => out.push(c),
        }
    }
    out
}

/// Minimal JSON string extractor for `"key": "value"` fields (handles escapes & \uXXXX).
pub fn extract_json_string(json: &str, key: &str) -> Option<String> {
    let needle = format!("\"{key}\"");
    let mut rest = json;
    while let Some(pos) = rest.find(&needle) {
        rest = &rest[pos + needle.len()..];
        let after_ws = rest.trim_start();
        let Some(after_colon) = after_ws.strip_prefix(':') else {
            continue;
        };
        let after_ws2 = after_colon.trim_start();
        let Some(mut s) = after_ws2.strip_prefix('"') else {
            continue;
        };
        let mut out = String::new();
        while !s.is_empty() {
            let mut chars = s.chars();
            let c = chars.next()?;
            s = chars.as_str();
            if c == '"' {
                return Some(out);
            }
            if c == '\\' {
                let esc = chars.next()?;
                s = chars.as_str();
                match esc {
                    '"' => out.push('"'),
                    '\\' => out.push('\\'),
                    '/' => out.push('/'),
                    'b' => out.push('\u{0008}'),
                    'f' => out.push('\u{000c}'),
                    'n' => out.push('\n'),
                    'r' => out.push('\r'),
                    't' => out.push('\t'),
                    'u' => {
                        if s.len() >= 4 {
                            let hex = &s[..4];
                            s = &s[4..];
                            if let Ok(code) = u16::from_str_radix(hex, 16) {
                                // Handle UTF-16 surrogate pairs
                                if (0xD800..=0xDBFF).contains(&code) && s.starts_with("\\u") && s.len() >= 6 {
                                    if let Ok(low) = u16::from_str_radix(&s[2..6], 16) {
                                        if (0xDC00..=0xDFFF).contains(&low) {
                                            s = &s[6..];
                                            let cp = 0x10000
                                                + (((code as u32 - 0xD800) << 10)
                                                    | (low as u32 - 0xDC00));
                                            if let Some(ch) = char::from_u32(cp) {
                                                out.push(ch);
                                                continue;
                                            }
                                        }
                                    }
                                }
                                if let Some(ch) = char::from_u32(code as u32) {
                                    out.push(ch);
                                }
                            }
                        }
                    }
                    other => out.push(other),
                }
            } else {
                out.push(c);
            }
        }
    }
    None
}

pub fn check_server(url: &str, token: &str) -> Result<(String, u128), String> {
    let base = url.trim().trim_end_matches('/');
    if base.is_empty() {
        return Err("server URL is empty".into());
    }
    let start = Instant::now();

    // 1. Try GET /v1/models (also validates Bearer token)
    let models_url = format!("{base}/v1/models");
    let mut cfg = format!("url = \"{}\"\n", escape_curl_val(&models_url));
    if !token.trim().is_empty() {
        cfg.push_str(&format!(
            "header = \"Authorization: Bearer {}\"\n",
            escape_curl_val(token.trim())
        ));
    }
    let out = run_curl_simple(&cfg, 6)?;
    let ms = start.elapsed().as_millis();
    if out.status == 200 {
        let model = extract_json_string(&out.body, "id").unwrap_or_else(|| "ready".into());
        return Ok((model, ms));
    }
    if out.status == 401 || out.status == 403 {
        return Err(format!("authentication failed (HTTP {})", out.status));
    }

    // 2. Fallback to GET /health
    let health_url = format!("{base}/health");
    let cfg2 = format!("url = \"{}\"\n", escape_curl_val(&health_url));
    let out2 = run_curl_simple(&cfg2, 6)?;
    let ms2 = start.elapsed().as_millis();
    if out2.status == 200 {
        let model = extract_json_string(&out2.body, "model")
            .or_else(|| extract_json_string(&out2.body, "status"))
            .unwrap_or_else(|| "ok".into());
        return Ok((model, ms2));
    }
    Err(format!(
        "server returned HTTP {} ({})",
        if out.status != 0 { out.status } else { out2.status },
        out.body.chars().take(120).collect::<String>()
    ))
}

struct CurlResponse {
    status: u16,
    body: String,
}

fn run_curl_simple(stdin_cfg: &str, timeout_secs: u64) -> Result<CurlResponse, String> {
    let mut child = Command::new("curl")
        .args([
            "-sS",
            "--max-time",
            &timeout_secs.to_string(),
            "-w",
            "\n__HTTP_CODE__:%{http_code}",
            "-K",
            "-",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("failed to run curl: {e}"))?;

    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(stdin_cfg.as_bytes());
    }
    let output = child.wait_with_output().map_err(|e| format!("curl wait failed: {e}"))?;
    if !output.status.success() {
        let err = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(if err.is_empty() { "connection failed".into() } else { err });
    }
    let full = String::from_utf8_lossy(&output.stdout);
    let (body, code_str) = full.rsplit_once("\n__HTTP_CODE__:").unwrap_or((&full, "0"));
    let status = code_str.trim().parse::<u16>().unwrap_or(0);
    Ok(CurlResponse {
        status,
        body: body.to_string(),
    })
}

pub fn transcribe_wav<F>(
    url: &str,
    wav: &[u8],
    token: &str,
    language: &str,
    prompt: &str,
    timeout_secs: u64,
    stream: bool,
    mut on_delta: F,
) -> Result<String, String>
where
    F: FnMut(&str),
{
    let base = url.trim().trim_end_matches('/');
    if base.is_empty() {
        return Err("server URL is empty".into());
    }
    let endpoint = format!("{base}/v1/audio/transcriptions");
    let pid = std::process::id();
    let wav_path = runtime_dir().join(format!("ferrite-yapyap-rec-{pid}.wav"));
    let hdr_path = runtime_dir().join(format!("ferrite-yapyap-hdr-{pid}.txt"));
    fs::write(&wav_path, wav).map_err(|e| format!("write temp wav: {e}"))?;

    // Build curl config via stdin so Bearer token never leaks into argv.
    let mut cfg = String::new();
    cfg.push_str(&format!("url = \"{}\"\n", escape_curl_val(&endpoint)));
    if !token.trim().is_empty() {
        cfg.push_str(&format!(
            "header = \"Authorization: Bearer {}\"\n",
            escape_curl_val(token.trim())
        ));
    }
    cfg.push_str(&format!(
        "form = \"file=@{};filename=speech.wav;type=audio/wav\"\n",
        escape_curl_val(&wav_path.to_string_lossy())
    ));
    cfg.push_str("form = \"model=whisper\"\n");
    if !language.trim().is_empty() {
        cfg.push_str(&format!(
            "form = \"language={}\"\n",
            escape_curl_val(language.trim())
        ));
    }
    if !prompt.trim().is_empty() {
        cfg.push_str(&format!(
            "form = \"prompt={}\"\n",
            escape_curl_val(prompt.trim())
        ));
    }
    if stream {
        cfg.push_str("form = \"stream=true\"\n");
    }

    let mut child = Command::new("curl")
        .args([
            "-sS",
            "--no-buffer",
            "--max-time",
            &timeout_secs.to_string(),
            "-D",
            &hdr_path.to_string_lossy(),
            "-K",
            "-",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| {
            let _ = fs::remove_file(&wav_path);
            format!("failed to run curl: {e}")
        })?;

    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(cfg.as_bytes());
    }

    let stdout = child.stdout.take().ok_or("no curl stdout")?;
    let reader = BufReader::new(stdout);
    let mut raw_body = String::new();
    let mut sse_pieces = String::new();
    let mut sse_done_text: Option<String> = None;
    let mut sse_error: Option<String> = None;
    let mut saw_sse = false;

    for line_res in reader.lines() {
        let Ok(line) = line_res else { break };
        let trimmed = line.trim();
        if let Some(payload) = trimmed.strip_prefix("data:") {
            saw_sse = true;
            let p = payload.trim();
            if p == "[DONE]" {
                break;
            }
            if let Some(kind) = extract_json_string(p, "type") {
                match kind.as_str() {
                    "transcript.text.delta" => {
                        if let Some(delta) = extract_json_string(p, "delta") {
                            if !delta.is_empty() {
                                sse_pieces.push_str(&delta);
                                on_delta(&delta);
                            }
                        }
                    }
                    "transcript.text.done" => {
                        if let Some(text) = extract_json_string(p, "text") {
                            sse_done_text = Some(text);
                        }
                    }
                    "error" => {
                        sse_error = extract_json_string(p, "message")
                            .or_else(|| Some("server reported error".into()));
                    }
                    _ => {}
                }
            }
        } else {
            raw_body.push_str(&line);
            raw_body.push('\n');
        }
    }

    let status = child.wait().map_err(|e| format!("curl wait: {e}"))?;
    let mut stderr_msg = String::new();
    if let Some(mut se) = child.stderr.take() {
        let _ = std::io::Read::read_to_string(&mut se, &mut stderr_msg);
    }
    let hdr_text = fs::read_to_string(&hdr_path).unwrap_or_default();
    let _ = fs::remove_file(&wav_path);
    let _ = fs::remove_file(&hdr_path);

    if !status.success() {
        return Err(format!("request failed: {}", stderr_msg.trim()));
    }

    // Parse final HTTP status code from headers (skip 100 Continue).
    let http_status = hdr_text
        .lines()
        .filter(|l| l.starts_with("HTTP/"))
        .filter_map(|l| l.split_whitespace().nth(1)?.parse::<u16>().ok())
        .last()
        .unwrap_or(200);

    if http_status != 200 {
        let detail = raw_body.trim().chars().take(240).collect::<String>();
        return Err(format!("server answered HTTP {http_status}: {detail}"));
    }
    if let Some(err) = sse_error {
        return Err(err);
    }
    if saw_sse {
        let final_text = sse_done_text.unwrap_or(sse_pieces);
        return Ok(final_text.trim().to_string());
    }
    let trimmed = raw_body.trim();
    if trimmed.starts_with('{') {
        if let Some(text) = extract_json_string(trimmed, "text") {
            return Ok(text.trim().to_string());
        }
    }
    Ok(trimmed.to_string())
}
