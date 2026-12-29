//! A scripted ACP v1 agent over real stdio pipes, compiled by the test helper
//! with `rustc`. It records its startup and every request to a trace file and
//! answers `initialize` as configured.

use std::fs::OpenOptions;
use std::io::{self, BufRead, Write};

fn main() {
    let mut trace = None;
    let mut protocol_version = 1u64;
    let mut agent_name = "Fake Agent".to_string();
    let mut agent_version = "1.2.3".to_string();
    let mut fail_initialize = None;
    let mut die_on_method = None;
    let mut stderr_text = None;
    let mut stderr_line_bytes: Option<usize> = None;
    let mut stdout_line_bytes: Option<usize> = None;
    let mut stdout_line_method: Option<String> = None;
    let mut malformed_lines: Option<usize> = None;
    let mut malformed_line_bytes: Option<usize> = None;
    let mut non_object_lines: Option<usize> = None;
    let mut non_object_line_bytes: Option<usize> = None;
    let mut notification_pad_bytes: Option<usize> = None;
    let mut initialize_frame_bytes: Option<usize> = None;
    let mut exit_before_initialize = false;
    let mut initialize_delay_ms = 0u64;
    let mut ignore_stdin_eof = false;
    let mut session_prefix = "fake-session".to_string();
    let mut fixed_session_id: Option<String> = None;
    let mut hang_on_method: Option<String> = None;
    let mut next_session = 0u64;
    let mut prompt_updates: Vec<String> = Vec::new();
    let mut prompt_stop_reason = "end_turn".to_string();
    let mut cancel_stop_reason = "cancelled".to_string();
    let mut prompt_error = None;
    let mut fail_method = None;
    let mut fail_message = "scripted method failure".to_string();
    let mut prompt_wait_for_cancel = false;
    let mut prompt_delay_ms = 0u64;
    let mut hang_prompt_remaining: Option<u64> = None;
    let mut cancel_updates: Vec<String> = Vec::new();
    let mut cancel_delay_ms = 0u64;
    let mut cancel_update_delay_ms = 0u64;
    let mut cancel_update_always = false;
    let mut stall_after_method: Option<String> = None;
    let mut arguments = std::env::args().skip(1);
    while let Some(argument) = arguments.next() {
        match argument.as_str() {
            "--probe" => std::process::exit(7),
            "--trace" => trace = arguments.next(),
            "--protocol-version" => {
                protocol_version = arguments.next().and_then(|value| value.parse().ok()).unwrap_or(1);
            }
            "--agent-name" => agent_name = arguments.next().unwrap_or_else(|| "Fake Agent".to_string()),
            "--agent-version" => agent_version = arguments.next().unwrap_or_else(|| "1.2.3".to_string()),
            "--fail-initialize" => fail_initialize = arguments.next(),
            "--die-on-method" => die_on_method = arguments.next(),
            "--stderr" => stderr_text = arguments.next(),
            "--stderr-line-bytes" => {
                stderr_line_bytes = arguments.next().and_then(|value| value.parse().ok());
            }
            "--stdout-line-bytes" => {
                stdout_line_bytes = arguments.next().and_then(|value| value.parse().ok());
            }
            "--stdout-line-bytes-method" => stdout_line_method = arguments.next(),
            "--malformed-lines" => {
                malformed_lines = arguments.next().and_then(|value| value.parse().ok());
            }
            "--malformed-line-bytes" => {
                malformed_line_bytes = arguments.next().and_then(|value| value.parse().ok());
            }
            "--non-object-lines" => {
                non_object_lines = arguments.next().and_then(|value| value.parse().ok());
            }
            "--non-object-line-bytes" => {
                non_object_line_bytes = arguments.next().and_then(|value| value.parse().ok());
            }
            "--notification-pad-bytes" => {
                notification_pad_bytes = arguments.next().and_then(|value| value.parse().ok());
            }
            "--initialize-frame-bytes" => {
                initialize_frame_bytes = arguments.next().and_then(|value| value.parse().ok());
            }
            "--exit-before-initialize" => exit_before_initialize = true,
            "--initialize-delay-ms" => {
                initialize_delay_ms = arguments.next().and_then(|value| value.parse().ok()).unwrap_or(0);
            }
            "--ignore-stdin-eof" => ignore_stdin_eof = true,
            "--session-id-prefix" => {
                session_prefix = arguments.next().unwrap_or_else(|| "fake-session".to_string());
            }
            "--fixed-session-id" => fixed_session_id = arguments.next(),
            "--hang-on-method" => hang_on_method = arguments.next(),
            "--prompt-update" => {
                if let Some(update) = arguments.next() {
                    prompt_updates.push(update);
                }
            }
            "--prompt-stop-reason" => {
                prompt_stop_reason = arguments.next().unwrap_or_else(|| "end_turn".to_string());
            }
            "--cancel-stop-reason" => {
                cancel_stop_reason = arguments.next().unwrap_or_else(|| "cancelled".to_string());
            }
            "--prompt-error" => prompt_error = arguments.next(),
            "--fail-method" => fail_method = arguments.next(),
            "--fail-message" => {
                fail_message = arguments
                    .next()
                    .unwrap_or_else(|| "scripted method failure".to_string());
            }
            "--prompt-wait-for-cancel" => prompt_wait_for_cancel = true,
            "--prompt-delay-ms" => {
                prompt_delay_ms = arguments.next().and_then(|value| value.parse().ok()).unwrap_or(0);
            }
            "--hang-prompt-times" => {
                hang_prompt_remaining = arguments.next().and_then(|value| value.parse().ok());
            }
            "--cancel-update" => {
                if let Some(update) = arguments.next() {
                    cancel_updates.push(update);
                }
            }
            "--cancel-update-always" => cancel_update_always = true,
            "--cancel-update-delay-ms" => {
                cancel_update_delay_ms = arguments.next().and_then(|value| value.parse().ok()).unwrap_or(0);
            }
            "--cancel-delay-ms" => {
                cancel_delay_ms = arguments.next().and_then(|value| value.parse().ok()).unwrap_or(0);
            }
            "--stall-after-method" => stall_after_method = arguments.next(),
            _ => {}
        }
    }
    if let Some(text) = stderr_text {
        eprintln!("{text}");
        let _ = io::stderr().flush();
    }
    if let Some(bytes) = stderr_line_bytes {
        let mut stderr = io::stderr();
        let chunk = vec![b'x'; 64 * 1024];
        let mut remaining = bytes;
        while remaining > 0 {
            let take = remaining.min(chunk.len());
            if stderr.write_all(&chunk[..take]).is_err() {
                break;
            }
            remaining -= take;
        }
        let _ = stderr.write_all(b"\n");
        let _ = stderr.flush();
    }
    let marker = std::env::var("COLA_FAKE_AGENT_MARKER").ok();
    let marker_json = match marker {
        Some(value) => format!("\"{}\"", escape(&value)),
        None => "null".to_string(),
    };
    record(
        trace.as_deref(),
        &format!(
            "start {{\"pid\":{},\"marker\":{marker_json}}}",
            std::process::id()
        ),
    );
    if exit_before_initialize {
        std::process::exit(2);
    }
    let stdin = io::stdin();
    let mut stdout = io::stdout();
    let mut pending_prompts: Vec<(String, String)> = Vec::new();
    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        record(trace.as_deref(), &format!("request {line}"));
        let method = string_field(line, "method").unwrap_or_default();
        if die_on_method.as_deref() == Some(method.as_str()) {
            std::process::exit(0);
        }
        if method == "session/cancel" {
            let session_id = string_field(line, "sessionId").unwrap_or_default();
            let pending_index = pending_prompts
                .iter()
                .position(|(_, pending)| pending == &session_id);
            if pending_index.is_some() || (cancel_update_always && !cancel_updates.is_empty()) {
                if cancel_update_delay_ms > 0 {
                    std::thread::sleep(std::time::Duration::from_millis(cancel_update_delay_ms));
                }
                for update in &cancel_updates {
                    let frame = format!(
                        "{{\"jsonrpc\":\"2.0\",\"method\":\"session/update\",\"params\":{{\"sessionId\":\"{}\",\"update\":{}}}}}",
                        escape(&session_id),
                        update
                    );
                    if writeln!(stdout, "{frame}").is_err() || stdout.flush().is_err() {
                        return;
                    }
                }
                if let Some(index) = pending_index {
                    let (id, _) = pending_prompts.remove(index);
                    if cancel_delay_ms > 0 {
                        std::thread::sleep(std::time::Duration::from_millis(cancel_delay_ms));
                    }
                    let response = format!(
                        "{{\"jsonrpc\":\"2.0\",\"id\":{id},\"result\":{{\"stopReason\":\"{}\"}}}}",
                        escape(&cancel_stop_reason)
                    );
                    if writeln!(stdout, "{response}").is_err() || stdout.flush().is_err() {
                        break;
                    }
                }
            }
            continue;
        }
        let Some(id) = id_token(line) else {
            continue;
        };
        if let Some(lines) = non_object_lines {
            let kinds = ["[]", "null", "true", "123"];
            for index in 0..lines {
                if index == 0
                    && let Some(bytes) = non_object_line_bytes.filter(|bytes| *bytes >= 2)
                {
                    if stdout.write_all(b"\"").is_err() {
                        return;
                    }
                    let chunk = vec![b'x'; 64 * 1024];
                    let mut remaining = bytes - 2;
                    while remaining > 0 {
                        let take = remaining.min(chunk.len());
                        if stdout.write_all(&chunk[..take]).is_err() {
                            return;
                        }
                        remaining -= take;
                    }
                    if stdout.write_all(b"\"\n").is_err() {
                        return;
                    }
                    continue;
                }
                let frame = kinds[index % kinds.len()];
                if writeln!(stdout, "{frame}").is_err() {
                    return;
                }
            }
            let _ = stdout.flush();
            return;
        }
        if let Some(bytes) = notification_pad_bytes.take() {
            if stdout
                .write_all(b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/test\",\"params\":{\"pad\":\"")
                .is_err()
            {
                return;
            }
            let chunk = vec![b'x'; 64 * 1024];
            let mut remaining = bytes;
            while remaining > 0 {
                let take = remaining.min(chunk.len());
                if stdout.write_all(&chunk[..take]).is_err() {
                    return;
                }
                remaining -= take;
            }
            if stdout.write_all(b"\"}}\n").is_err() {
                return;
            }
            let _ = stdout.flush();
        }
        if let Some(lines) = malformed_lines {
            let bytes = malformed_line_bytes.unwrap_or(1024);
            let chunk = vec![b'x'; 64 * 1024];
            for _ in 0..lines {
                let mut remaining = bytes;
                while remaining > 0 {
                    let take = remaining.min(chunk.len());
                    if stdout.write_all(&chunk[..take]).is_err() {
                        return;
                    }
                    remaining -= take;
                }
                if stdout.write_all(b"\n").is_err() {
                    return;
                }
            }
            let _ = stdout.flush();
            return;
        }
        if let Some(bytes) = stdout_line_bytes.filter(|_| {
            stdout_line_method
                .as_deref()
                .is_none_or(|expected| expected == method)
        }) {
            let chunk = vec![b'x'; 64 * 1024];
            let mut remaining = bytes;
            while remaining > 0 {
                let take = remaining.min(chunk.len());
                if stdout.write_all(&chunk[..take]).is_err() {
                    break;
                }
                remaining -= take;
            }
            let _ = stdout.flush();
            loop {
                std::thread::sleep(std::time::Duration::from_secs(1));
            }
        }
        if hang_on_method.as_deref() == Some(method.as_str()) {
            continue;
        }
        let response = if method == "initialize" {
            if initialize_delay_ms > 0 {
                std::thread::sleep(std::time::Duration::from_millis(initialize_delay_ms));
            }
            match &fail_initialize {
                Some(message) => format!(
                    "{{\"jsonrpc\":\"2.0\",\"id\":{id},\"error\":{{\"code\":-32000,\"message\":\"{}\"}}}}",
                    escape(message)
                ),
                None => {
                    let render = |pad: &str| {
                        format!(
                            "{{\"jsonrpc\":\"2.0\",\"id\":{id},\"result\":{{\"protocolVersion\":{protocol_version},\"agentCapabilities\":{{\"loadSession\":false,\"promptCapabilities\":{{\"image\":false}},\"mcpCapabilities\":{{\"http\":false,\"sse\":false}},\"sessionCapabilities\":{{}}}},\"agentInfo\":{{\"name\":\"{}\",\"version\":\"{}\"}},\"authMethods\":[],\"pad\":\"{pad}\"}}}}",
                            escape(&agent_name),
                            escape(&agent_version)
                        )
                    };
                    let base = render("");
                    match initialize_frame_bytes {
                        Some(target) if target >= base.len() => render(&"x".repeat(target - base.len())),
                        _ => base,
                    }
                }
            }
        } else if fail_method.as_deref() == Some(method.as_str()) {
            format!(
                "{{\"jsonrpc\":\"2.0\",\"id\":{id},\"error\":{{\"code\":-32000,\"message\":\"{}\"}}}}",
                escape(&fail_message)
            )
        } else if method == "session/new" {
            let session_id = match &fixed_session_id {
                Some(id) => id.clone(),
                None => {
                    next_session += 1;
                    format!("{}-{}-{}", session_prefix, std::process::id(), next_session)
                }
            };
            format!(
                "{{\"jsonrpc\":\"2.0\",\"id\":{id},\"result\":{{\"sessionId\":\"{}\"}}}}",
                escape(&session_id)
            )
        } else if method == "session/prompt" {
            let session_id = string_field(line, "sessionId").unwrap_or_default();
            if let Some(remaining) = hang_prompt_remaining.as_mut()
                && *remaining > 0
            {
                *remaining -= 1;
                continue;
            }
            for update in &prompt_updates {
                let frame = format!(
                    "{{\"jsonrpc\":\"2.0\",\"method\":\"session/update\",\"params\":{{\"sessionId\":\"{}\",\"update\":{}}}}}",
                    escape(&session_id),
                    update
                );
                if writeln!(stdout, "{frame}").is_err() || stdout.flush().is_err() {
                    return;
                }
            }
            if prompt_delay_ms > 0 && !prompt_wait_for_cancel && prompt_error.is_none() {
                std::thread::sleep(std::time::Duration::from_millis(prompt_delay_ms));
            }
            match &prompt_error {
                Some(message) => format!(
                    "{{\"jsonrpc\":\"2.0\",\"id\":{id},\"error\":{{\"code\":-32000,\"message\":\"{}\"}}}}",
                    escape(message)
                ),
                None if prompt_wait_for_cancel => {
                    pending_prompts.push((id.to_string(), session_id));
                    continue;
                }
                None => format!(
                    "{{\"jsonrpc\":\"2.0\",\"id\":{id},\"result\":{{\"stopReason\":\"{}\"}}}}",
                    escape(&prompt_stop_reason)
                ),
            }
        } else {
            format!("{{\"jsonrpc\":\"2.0\",\"id\":{id},\"result\":{{}}}}")
        };
        if writeln!(stdout, "{response}").is_err() || stdout.flush().is_err() {
            break;
        }
        if stall_after_method.as_deref() == Some(method.as_str()) {
            loop {
                std::thread::sleep(std::time::Duration::from_secs(1));
            }
        }
    }
    if ignore_stdin_eof {
        loop {
            std::thread::sleep(std::time::Duration::from_secs(1));
        }
    }
}

fn record(trace: Option<&str>, line: &str) {
    let Some(path) = trace else { return };
    let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path) else {
        return;
    };
    let _ = writeln!(file, "{line}");
}

fn string_field(line: &str, key: &str) -> Option<String> {
    let needle = format!("\"{key}\":\"");
    let start = line.find(&needle)? + needle.len();
    let rest = &line[start..];
    let mut out = String::new();
    let mut escaped = false;
    for character in rest.chars() {
        if escaped {
            out.push(character);
            escaped = false;
            continue;
        }
        match character {
            '\\' => escaped = true,
            '"' => return Some(out),
            other => out.push(other),
        }
    }
    None
}

fn id_token(line: &str) -> Option<&str> {
    let start = line.find("\"id\":")? + 5;
    let rest = line[start..].trim_start();
    if rest.starts_with('"') {
        let end = rest[1..].find('"')? + 2;
        return Some(&rest[..end]);
    }
    let length = rest
        .find(|character: char| !character.is_ascii_digit())
        .unwrap_or(rest.len());
    (length > 0).then(|| &rest[..length])
}

fn escape(value: &str) -> String {
    let mut out = String::new();
    for character in value.chars() {
        match character {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            other => out.push(other),
        }
    }
    out
}
