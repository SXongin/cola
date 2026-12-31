//! A scripted ACP v1 agent over real stdio pipes, compiled by the test helper
//! with `rustc`. It records its startup and every request to a trace file and
//! answers `initialize` as configured.

use std::collections::HashMap;
use std::fs::OpenOptions;
use std::io::{self, BufRead, Write};

fn main() {
    let mut trace = None;
    let mut protocol_version = 1u64;
    let mut agent_name = "Fake Agent".to_string();
    let mut agent_version = "1.2.3".to_string();
    let mut fail_initialize = None;
    let mut die_on_method = None;
    let mut die_after_response_method: Option<String> = None;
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
    let mut load_session = false;
    let mut prompt_image = false;
    let mut prompt_embedded_context = false;
    let mut prompt_audio = false;
    let mut omit_prompt_capabilities = false;
    let mut session_capabilities: Vec<String> = Vec::new();
    let mut listed_sessions: Vec<String> = Vec::new();
    let mut static_list_snapshot = false;
    let mut load_replay: Vec<String> = Vec::new();
    let mut list_page_size: Option<usize> = None;
    let mut close_delay_ms = 0u64;
    let mut set_title_delay_ms = 0u64;
    let mut set_title_updated_at: Option<String> = None;
    let mut delete_delay_ms = 0u64;
    let mut new_session_title: Option<String> = None;
    let mut title_overrides: HashMap<String, String> = HashMap::new();
    let mut updated_at_overrides: HashMap<String, String> = HashMap::new();
    let mut config_options: Vec<String> = Vec::new();
    let mut config_modes: Option<String> = None;
    let mut config_set_result: Option<String> = None;
    let mut config_set_omit_options = false;
    let mut empty_config_options = false;
    let mut config_update_on_set: Option<String> = None;
    let mut set_config_delay_ms = 0u64;
    let mut load_delay_ms = 0u64;
    let mut session_prefix = "fake-session".to_string();
    let mut fixed_session_id: Option<String> = None;
    let mut hang_on_method: Option<String> = None;
    let mut hang_method_remaining: Option<u32> = None;
    let mut next_session = 0u64;
    let mut prompt_updates: Vec<String> = Vec::new();
    let mut session_updates: Vec<(String, String)> = Vec::new();
    let mut child_updates: Vec<String> = Vec::new();
    let mut child_session_id = "fake-child-1".to_string();
    let mut client_request_session_override: Option<String> = None;
    let mut defer_prompt_updates = false;
    let mut prompt_stop_reason = "end_turn".to_string();
    let mut cancel_stop_reason = "cancelled".to_string();
    let mut prompt_error = None;
    let mut fail_method = None;
    let mut fail_method_remaining: Option<u32> = None;
    let mut fail_message = "scripted method failure".to_string();
    let mut prompt_wait_for_cancel = false;
    let mut prompt_delay_ms = 0u64;
    let mut prompt_updated_at: Option<String> = None;
    let mut hang_prompt_remaining: Option<u64> = None;
    let mut cancel_updates: Vec<String> = Vec::new();
    let mut cancel_delay_ms = 0u64;
    let mut cancel_update_delay_ms = 0u64;
    let mut cancel_update_always = false;
    let mut stall_after_method: Option<String> = None;
    let mut stall_after_method_until: Option<String> = None;
    let mut client_requests: Vec<String> = Vec::new();
    let mut client_notifications: Vec<String> = Vec::new();
    let mut client_notifications_after_response: Vec<String> = Vec::new();
    let mut notifications_on_method: Vec<(String, String)> = Vec::new();
    let mut client_request_trigger = "session/prompt".to_string();
    let mut client_request_force_on: Option<String> = None;
    let mut client_request_next: Option<usize> = None;
    let mut client_request_session = String::new();
    let mut client_request_request_id: Option<String> = None;
    let mut last_authenticate_id: Option<String> = None;
    let mut first_authenticate_id: Option<String> = None;
    let mut client_request_pending: HashMap<String, usize> = HashMap::new();
    let mut client_request_counter = 0u64;
    let mut client_request_terminal_id: Option<String> = None;
    let mut client_request_delay_ms = 0u64;
    let mut client_request_until: Option<String> = None;
    let mut auth_methods: Vec<String> = Vec::new();
    let mut auth_status_states: Vec<String> = Vec::new();
    let mut authenticate_wait_for_client_request = false;
    let mut pending_authenticate: Option<String> = None;
    let mut hold_unauthenticated_status = false;
    let mut pending_auth_status: Option<(String, String)> = None;
    let mut hold_auth_required_at: Option<u64> = None;
    let mut auth_required_seen = 0u64;
    let mut held_auth_required: Option<String> = None;
    let mut client_request_times: Option<u32> = None;
    let mut auth_required_method: Option<String> = None;
    let mut auth_required_remaining: Option<u32> = None;
    let mut client_requests_parallel = false;
    let mut die_after_client_responses: Option<u64> = None;
    let mut die_after_client_responses_delay_ms = 0u64;
    let mut client_responses_seen = 0u64;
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
            "--die-after-response-method" => {
                die_after_response_method = arguments.next();
            }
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
            "--load-session" => load_session = true,
            "--prompt-image" => prompt_image = true,
            "--prompt-embedded-context" => prompt_embedded_context = true,
            "--prompt-audio" => prompt_audio = true,
            "--omit-prompt-capabilities" => omit_prompt_capabilities = true,
            "--session-capability" => {
                if let Some(capability) = arguments.next() {
                    session_capabilities.push(capability);
                }
            }
            "--listed-session" => {
                if let Some(session) = arguments.next() {
                    listed_sessions.push(session);
                }
            }
            "--static-list-snapshot" => static_list_snapshot = true,
            "--load-replay" => {
                if let Some(update) = arguments.next() {
                    load_replay.push(update);
                }
            }
            "--list-page-size" => {
                list_page_size = arguments.next().and_then(|value| value.parse().ok());
            }
            "--close-delay-ms" => {
                close_delay_ms = arguments.next().and_then(|value| value.parse().ok()).unwrap_or(0);
            }
            "--set-title-delay-ms" => {
                set_title_delay_ms = arguments.next().and_then(|value| value.parse().ok()).unwrap_or(0);
            }
            "--set-title-updated-at" => {
                set_title_updated_at = arguments.next();
            }
            "--delete-delay-ms" => {
                delete_delay_ms = arguments.next().and_then(|value| value.parse().ok()).unwrap_or(0);
            }
            "--new-session-title" => new_session_title = arguments.next(),
            "--config-option" => {
                if let Some(option) = arguments.next() {
                    config_options.push(option);
                }
            }
            "--config-modes" => config_modes = arguments.next(),
            "--config-set-result" => config_set_result = arguments.next(),
            "--config-set-omit-options" => config_set_omit_options = true,
            "--empty-config-options" => empty_config_options = true,
            "--config-update-on-set" => config_update_on_set = arguments.next(),
            "--set-config-delay-ms" => {
                set_config_delay_ms = arguments.next().and_then(|value| value.parse().ok()).unwrap_or(0);
            }
            "--load-delay-ms" => {
                load_delay_ms = arguments.next().and_then(|value| value.parse().ok()).unwrap_or(0);
            }
            "--session-id-prefix" => {
                session_prefix = arguments.next().unwrap_or_else(|| "fake-session".to_string());
            }
            "--fixed-session-id" => fixed_session_id = arguments.next(),
            "--hang-on-method" => hang_on_method = arguments.next(),
            "--hang-method-times" => {
                hang_method_remaining = arguments.next().and_then(|value| value.parse().ok());
            }
            "--prompt-update" => {
                if let Some(update) = arguments.next() {
                    prompt_updates.push(update);
                }
            }
            "--session-update" => {
                if let (Some(session), Some(update)) = (arguments.next(), arguments.next()) {
                    session_updates.push((session, update));
                }
            }
            "--child-session-id" => {
                if let Some(id) = arguments.next() {
                    child_session_id = id;
                }
            }
            "--child-update" => {
                if let Some(update) = arguments.next() {
                    child_updates.push(update);
                }
            }
            "--client-request-session" => {
                client_request_session_override = arguments.next();
            }
            "--defer-prompt-updates-until-client-requests" => defer_prompt_updates = true,
            "--prompt-stop-reason" => {
                prompt_stop_reason = arguments.next().unwrap_or_else(|| "end_turn".to_string());
            }
            "--cancel-stop-reason" => {
                cancel_stop_reason = arguments.next().unwrap_or_else(|| "cancelled".to_string());
            }
            "--prompt-error" => prompt_error = arguments.next(),
            "--fail-method" => fail_method = arguments.next(),
            "--fail-method-times" => {
                fail_method_remaining = arguments.next().and_then(|value| value.parse().ok());
            }
            "--fail-message" => {
                fail_message = arguments
                    .next()
                    .unwrap_or_else(|| "scripted method failure".to_string());
            }
            "--prompt-wait-for-cancel" => prompt_wait_for_cancel = true,
            "--prompt-delay-ms" => {
                prompt_delay_ms = arguments.next().and_then(|value| value.parse().ok()).unwrap_or(0);
            }
            "--prompt-updated-at" => {
                prompt_updated_at = arguments.next();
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
            "--stall-after-method-until" => stall_after_method_until = arguments.next(),
            "--client-request" => {
                if let Some(request) = arguments.next() {
                    client_requests.push(request);
                }
            }
            "--client-notification" => {
                if let Some(notification) = arguments.next() {
                    client_notifications.push(notification);
                }
            }
            "--client-notification-after-response" => {
                if let Some(notification) = arguments.next() {
                    client_notifications_after_response.push(notification);
                }
            }
            "--notify-on-method" => {
                if let (Some(method), Some(template)) = (arguments.next(), arguments.next()) {
                    notifications_on_method.push((method, template));
                }
            }
            "--client-request-trigger" => {
                if let Some(trigger) = arguments.next() {
                    client_request_trigger = trigger;
                }
            }
            "--client-request-force-on" => {
                client_request_force_on = arguments.next();
            }
            "--client-request-delay-ms" => {
                client_request_delay_ms = arguments.next().and_then(|value| value.parse().ok()).unwrap_or(0);
            }
            "--client-request-until" => client_request_until = arguments.next(),
            "--client-requests-parallel" => client_requests_parallel = true,
            "--auth-method" => {
                if let Some(method) = arguments.next() {
                    auth_methods.push(method);
                }
            }
            "--auth-status-state" => {
                if let Some(state) = arguments.next() {
                    auth_status_states.push(state);
                }
            }
            "--authenticate-wait-for-client-request" => authenticate_wait_for_client_request = true,
            "--hold-unauthenticated-status-until-session-new" => hold_unauthenticated_status = true,
            "--hold-auth-required-at" => {
                hold_auth_required_at = arguments.next().and_then(|value| value.parse().ok());
            }
            "--client-request-times" => {
                client_request_times = arguments.next().and_then(|value| value.parse().ok());
            }
            "--auth-required-method" => auth_required_method = arguments.next(),
            "--auth-required-times" => {
                auth_required_remaining = arguments.next().and_then(|value| value.parse().ok());
            }
            "--die-after-client-responses" => {
                die_after_client_responses = arguments.next().and_then(|value| value.parse().ok());
            }
            "--die-after-client-responses-delay-ms" => {
                die_after_client_responses_delay_ms =
                    arguments.next().and_then(|value| value.parse().ok()).unwrap_or(0);
            }
            _ => {}
        }
    }
    for update in child_updates {
        session_updates.push((child_session_id.clone(), update));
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
    let session_capabilities_json = session_capabilities
        .iter()
        .map(|capability| format!("\"{}\":{{}}", escape(capability)))
        .collect::<Vec<_>>()
        .join(",");
    let config_options_json = if empty_config_options {
        ",\"configOptions\":[]".to_string()
    } else if config_options.is_empty() {
        String::new()
    } else {
        format!(",\"configOptions\":[{}]", config_options.join(","))
    };
    let config_modes_json = config_modes
        .as_ref()
        .map(|modes| format!(",\"modes\":{modes}"))
        .unwrap_or_default();
    let prompt_capabilities_json = if omit_prompt_capabilities {
        String::new()
    } else {
        format!(
            ",\"promptCapabilities\":{{\"image\":{prompt_image},\"audio\":{prompt_audio},\"embeddedContext\":{prompt_embedded_context}}}"
        )
    };
    let auth_methods_json = auth_methods.join(",");
    let auth_capability_json = if auth_status_states.is_empty() {
        String::new()
    } else {
        ",\"auth\":{\"status\":{}}".to_string()
    };
    let stdin = io::stdin();
    let mut stdout = io::stdout();
    let mut pending_prompts: Vec<(String, String)> = Vec::new();
    let mut deferred_prompts: Vec<(String, String)> = Vec::new();
    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        record(trace.as_deref(), &format!("request {line}"));
        let method = string_field(line, "method").unwrap_or_default();
        if method.is_empty() {
            record(trace.as_deref(), &format!("client_response {line}"));
            client_responses_seen += 1;
            for notification in &client_notifications_after_response {
                if !send_client_notification(
                    &mut stdout,
                    trace.as_deref(),
                    notification,
                    &client_request_session,
                    client_request_request_id.as_deref(),
                    Some(line),
                ) {
                    return;
                }
            }
            if die_after_client_responses.is_some_and(|limit| client_responses_seen >= limit) {
                if die_after_client_responses_delay_ms > 0 {
                    std::thread::sleep(std::time::Duration::from_millis(
                        die_after_client_responses_delay_ms,
                    ));
                }
                std::process::exit(0);
            }
            if let Some(id) = id_token(line) {
                let key = id.trim_matches('"').to_string();
                if let Some(index) = client_request_pending.remove(&key) {
                    if let Some(terminal_id) = string_field(line, "terminalId") {
                        client_request_terminal_id = Some(terminal_id);
                    }
                    if client_requests_parallel {
                        if client_request_pending.is_empty() {
                            client_request_next = None;
                            if let Some((id, session_id)) = deferred_prompts.first().cloned() {
                                deferred_prompts.remove(0);
                                if let Some(frame) = emit_scripted_prompt(
                                    &mut stdout,
                                    trace.as_deref(),
                                    &id,
                                    &session_id,
                                    &prompt_updates,
                                    &prompt_stop_reason,
                                    prompt_error.as_deref(),
                                    prompt_delay_ms,
                                    prompt_wait_for_cancel,
                                    &mut pending_prompts,
                                    client_request_terminal_id.as_deref(),
                                    Some(line),
                                ) {
                                    if writeln!(stdout, "{frame}").is_err() || stdout.flush().is_err() {
                                        break;
                                    }
                                }
                            }
                        }
                    } else if client_request_force_on.is_some() {
                        client_request_next = None;
                    } else {
                        let next = index + 1;
                        if next < client_requests.len() {
                            if client_request_delay_ms > 0 {
                                std::thread::sleep(std::time::Duration::from_millis(client_request_delay_ms));
                            }
                            if !send_client_request(
                                &mut stdout,
                                trace.as_deref(),
                                &client_requests,
                                next,
                                &client_request_session,
                                Some(line),
                                client_request_terminal_id.as_deref(),
                                client_request_request_id.as_deref(),
                                last_authenticate_id.as_deref(),
                                first_authenticate_id.as_deref(),
                                &mut client_request_counter,
                                &mut client_request_pending,
                            ) {
                                return;
                            }
                        } else {
                            client_request_next = None;
                            if let Some((id, session_id)) = deferred_prompts.first().cloned() {
                                deferred_prompts.remove(0);
                                let response = emit_scripted_prompt(
                                    &mut stdout,
                                    trace.as_deref(),
                                    &id,
                                    &session_id,
                                    &prompt_updates,
                                    &prompt_stop_reason,
                                    prompt_error.as_deref(),
                                    prompt_delay_ms,
                                    prompt_wait_for_cancel,
                                    &mut pending_prompts,
                                    client_request_terminal_id.as_deref(),
                                    Some(line),
                                );
                                match response {
                                    Some(frame) => {
                                        if writeln!(stdout, "{frame}").is_err() || stdout.flush().is_err() {
                                            break;
                                        }
                                    }
                                    None => {}
                                }
                            }
                        }
                    }
                }
            }
            if let Some(auth_id) = pending_authenticate.clone()
                && client_request_pending.is_empty()
                && client_request_next.is_none()
            {
                pending_authenticate = None;
                let response = format!("{{\"jsonrpc\":\"2.0\",\"id\":{auth_id},\"result\":{{}}}}");
                if writeln!(stdout, "{response}").is_err() || stdout.flush().is_err() {
                    break;
                }
            }
            continue;
        }
        if client_request_force_on.as_deref() == Some(method.as_str())
            && (client_request_counter as usize) < client_requests.len()
        {
            let index = client_request_counter as usize;
            let session_id = client_request_session_override.clone().unwrap_or_else(|| {
                string_field(line, "sessionId").unwrap_or_else(|| client_request_session.clone())
            });
            if let Some(path) = &client_request_until {
                while !std::path::Path::new(path).exists() {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
            }
            if !send_client_request(
                &mut stdout,
                trace.as_deref(),
                &client_requests,
                index,
                &session_id,
                None,
                client_request_terminal_id.as_deref(),
                None,
                last_authenticate_id.as_deref(),
                first_authenticate_id.as_deref(),
                &mut client_request_counter,
                &mut client_request_pending,
            ) {
                return;
            }
        }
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
        if method == "authenticate" {
            let authenticate_id = id.trim_matches('"').to_string();
            if first_authenticate_id.is_none() {
                first_authenticate_id = Some(authenticate_id.clone());
            }
            last_authenticate_id = Some(authenticate_id);
        }
        let line_session = string_field(line, "sessionId").unwrap_or_default();
        if method == client_request_trigger
            && !client_requests.is_empty()
            && client_request_next.is_none()
            && client_request_pending.is_empty()
            && client_request_times.is_none_or(|remaining| remaining > 0)
        {
            if let Some(remaining) = client_request_times.as_mut() {
                *remaining -= 1;
            }
            client_request_session = client_request_session_override
                .clone()
                .unwrap_or_else(|| string_field(line, "sessionId").unwrap_or_default());
            client_request_request_id = id_token(line).map(str::to_string);
            client_request_next = Some(0);
            for notification in &client_notifications {
                if !send_client_notification(
                    &mut stdout,
                    trace.as_deref(),
                    notification,
                    &client_request_session,
                    client_request_request_id.as_deref(),
                    None,
                ) {
                    return;
                }
            }
            if client_request_delay_ms > 0 {
                std::thread::sleep(std::time::Duration::from_millis(client_request_delay_ms));
            }
            let count = if client_requests_parallel {
                client_requests.len()
            } else {
                1
            };
            for index in 0..count {
                if !send_client_request(
                    &mut stdout,
                    trace.as_deref(),
                    &client_requests,
                    index,
                    &client_request_session,
                    None,
                    client_request_terminal_id.as_deref(),
                    client_request_request_id.as_deref(),
                    last_authenticate_id.as_deref(),
                    first_authenticate_id.as_deref(),
                    &mut client_request_counter,
                    &mut client_request_pending,
                ) {
                    return;
                }
            }
        }
        for (expected, template) in &notifications_on_method {
            if expected == &method
                && !send_client_notification(
                    &mut stdout,
                    trace.as_deref(),
                    template,
                    &line_session,
                    Some(id),
                    None,
                )
            {
                return;
            }
        }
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
            let should_hang = match hang_method_remaining.as_mut() {
                Some(remaining) if *remaining == 0 => false,
                Some(remaining) => {
                    *remaining -= 1;
                    true
                }
                None => true,
            };
            if should_hang {
                continue;
            }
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
                            "{{\"jsonrpc\":\"2.0\",\"id\":{id},\"result\":{{\"protocolVersion\":{protocol_version},\"agentCapabilities\":{{\"loadSession\":{load_session}{prompt_capabilities_json},\"mcpCapabilities\":{{\"http\":false,\"sse\":false}},\"sessionCapabilities\":{{{session_capabilities_json}}}{auth_capability_json}}},\"agentInfo\":{{\"name\":\"{}\",\"version\":\"{}\"}},\"authMethods\":[{auth_methods_json}],\"pad\":\"{pad}\"}}}}",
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
        } else if auth_required_method.as_deref() == Some(method.as_str())
            && auth_required_remaining.is_none_or(|remaining| remaining > 0)
        {
            if let Some(remaining) = auth_required_remaining.as_mut() {
                *remaining -= 1;
            }
            auth_required_seen += 1;
            if hold_auth_required_at == Some(auth_required_seen) {
                held_auth_required = Some(id.to_string());
                continue;
            }
            format!(
                "{{\"jsonrpc\":\"2.0\",\"id\":{id},\"error\":{{\"code\":-32000,\"message\":\"Authentication required\"}}}}"
            )
        } else if fail_method.as_deref() == Some(method.as_str())
            && fail_method_remaining.is_none_or(|remaining| remaining > 0)
        {
            if let Some(remaining) = fail_method_remaining.as_mut() {
                *remaining -= 1;
            }
            format!(
                "{{\"jsonrpc\":\"2.0\",\"id\":{id},\"error\":{{\"code\":-32000,\"message\":\"{}\"}}}}",
                escape(&fail_message)
            )
        } else if method == "auth/status" {
            let state = if auth_status_states.len() > 1 {
                auth_status_states.remove(0)
            } else {
                auth_status_states
                    .first()
                    .cloned()
                    .unwrap_or_else(|| "authenticated".to_string())
            };
            if hold_unauthenticated_status && state == "unauthenticated" {
                pending_auth_status = Some((id.to_string(), state));
                continue;
            }
            format!(
                "{{\"jsonrpc\":\"2.0\",\"id\":{id},\"result\":{{\"state\":\"{}\"}}}}",
                escape(&state)
            )
        } else if method == "authenticate" {
            if authenticate_wait_for_client_request
                && client_request_trigger == "authenticate"
                && !client_requests.is_empty()
                && !client_request_pending.is_empty()
            {
                pending_authenticate = Some(id.to_string());
                continue;
            }
            format!("{{\"jsonrpc\":\"2.0\",\"id\":{id},\"result\":{{}}}}")
        } else if method == "session/new" {
            let session_id = match &fixed_session_id {
                Some(id) => id.clone(),
                None => {
                    next_session += 1;
                    format!("{}-{}-{}", session_prefix, std::process::id(), next_session)
                }
            };
            let cwd = string_field(line, "cwd").unwrap_or_default();
            let title = new_session_title
                .as_ref()
                .map(|title| format!(",\"title\":\"{}\"", escape(title)))
                .unwrap_or_default();
            listed_sessions.push(format!(
                "{{\"sessionId\":\"{}\",\"cwd\":\"{}\"{title}}}",
                escape(&session_id),
                escape(&cwd)
            ));
            format!(
                "{{\"jsonrpc\":\"2.0\",\"id\":{id},\"result\":{{\"sessionId\":\"{}\"{config_options_json}{config_modes_json}}}}}",
                escape(&session_id)
            )
        } else if method == "session/list" {
            let start = string_field(line, "cursor")
                .and_then(|cursor| cursor.parse::<usize>().ok())
                .unwrap_or(0);
            let end = match list_page_size {
                Some(size) if size > 0 => (start + size).min(listed_sessions.len()),
                _ => listed_sessions.len(),
            };
            let slice = if start < listed_sessions.len() {
                &listed_sessions[start..end]
            } else {
                &[]
            };
            let sessions = slice
                .iter()
                .map(|row| {
                    if static_list_snapshot {
                        row.clone()
                    } else {
                        apply_row_overrides(row, &title_overrides, &updated_at_overrides)
                    }
                })
                .collect::<Vec<_>>()
                .join(",");
            let next_cursor = (end < listed_sessions.len())
                .then(|| format!(",\"nextCursor\":\"{}\"", escape(&end.to_string())))
                .unwrap_or_default();
            format!(
                "{{\"jsonrpc\":\"2.0\",\"id\":{id},\"result\":{{\"sessions\":[{sessions}]{next_cursor}}}}}"
            )
        } else if method == "session/set_title" {
            let session_id = string_field(line, "sessionId").unwrap_or_default();
            let title = string_field(line, "title").unwrap_or_default();
            title_overrides.insert(session_id.clone(), title.clone());
            updated_at_overrides.insert(
                session_id,
                set_title_updated_at.clone().unwrap_or_else(current_rfc3339_ms),
            );
            if set_title_delay_ms > 0 {
                std::thread::sleep(std::time::Duration::from_millis(set_title_delay_ms));
            }
            format!(
                "{{\"jsonrpc\":\"2.0\",\"id\":{id},\"result\":{{\"title\":\"{}\"}}}}",
                escape(&title)
            )
        } else if method == "session/delete" {
            if delete_delay_ms > 0 {
                std::thread::sleep(std::time::Duration::from_millis(delete_delay_ms));
            }
            format!("{{\"jsonrpc\":\"2.0\",\"id\":{id},\"result\":{{}}}}")
        } else if method == "session/close" {
            if close_delay_ms > 0 {
                std::thread::sleep(std::time::Duration::from_millis(close_delay_ms));
            }
            format!("{{\"jsonrpc\":\"2.0\",\"id\":{id},\"result\":{{}}}}")
        } else if method == "session/load" {
            if load_delay_ms > 0 {
                std::thread::sleep(std::time::Duration::from_millis(load_delay_ms));
            }
            let session_id = string_field(line, "sessionId").unwrap_or_default();
            for update in &load_replay {
                let frame = format!(
                    "{{\"jsonrpc\":\"2.0\",\"method\":\"session/update\",\"params\":{{\"sessionId\":\"{}\",\"update\":{}}}}}",
                    escape(&session_id),
                    update
                );
                if writeln!(stdout, "{frame}").is_err() || stdout.flush().is_err() {
                    return;
                }
            }
            let load = if config_options_json.is_empty() && config_modes_json.is_empty() {
                String::new()
            } else {
                format!("{config_options_json}{config_modes_json}")
            };
            format!(
                "{{\"jsonrpc\":\"2.0\",\"id\":{id},\"result\":{{{}}}}}",
                load.trim_start_matches(',')
            )
        } else if method == "session/resume" {
            let load = if config_options_json.is_empty() && config_modes_json.is_empty() {
                String::new()
            } else {
                format!("{config_options_json}{config_modes_json}")
            };
            format!(
                "{{\"jsonrpc\":\"2.0\",\"id\":{id},\"result\":{{{}}}}}",
                load.trim_start_matches(',')
            )
        } else if method == "session/set_config_option" {
            if set_config_delay_ms > 0 {
                std::thread::sleep(std::time::Duration::from_millis(set_config_delay_ms));
            }
            if let Some(update) = &config_update_on_set {
                let sid = string_field(line, "sessionId").unwrap_or_default();
                let frame = format!(
                    "{{\"jsonrpc\":\"2.0\",\"method\":\"session/update\",\"params\":{{\"sessionId\":\"{}\",\"update\":{{\"sessionUpdate\":\"config_option_update\",\"configOptions\":{update}}}}}}}",
                    escape(&sid)
                );
                if writeln!(stdout, "{frame}").is_err() || stdout.flush().is_err() {
                    return;
                }
            }
            let result = if config_set_omit_options {
                "{}".to_string()
            } else if let Some(result) = &config_set_result {
                format!("{{\"configOptions\":{result}}}")
            } else if !config_options.is_empty() {
                format!("{{\"configOptions\":[{}]}}", config_options.join(","))
            } else {
                "{}".to_string()
            };
            format!("{{\"jsonrpc\":\"2.0\",\"id\":{id},\"result\":{result}}}")
        } else if method == "session/prompt" {
            let session_id = string_field(line, "sessionId").unwrap_or_default();
            updated_at_overrides.insert(
                session_id.clone(),
                prompt_updated_at.clone().unwrap_or_else(current_rfc3339_ms),
            );
            if let Some(remaining) = hang_prompt_remaining.as_mut()
                && *remaining > 0
            {
                *remaining -= 1;
                continue;
            }
            if defer_prompt_updates && !prompt_updates.is_empty() && client_request_next.is_some() {
                deferred_prompts.push((id.to_string(), session_id));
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
            for (target, update) in &session_updates {
                let frame = format!(
                    "{{\"jsonrpc\":\"2.0\",\"method\":\"session/update\",\"params\":{{\"sessionId\":\"{}\",\"update\":{}}}}}",
                    escape(target),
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
        let mut response = response;
        if method == "session/new"
            && let Some((status_id, state)) = pending_auth_status.take()
        {
            response.push('\n');
            response.push_str(&format!(
                "{{\"jsonrpc\":\"2.0\",\"id\":{status_id},\"result\":{{\"state\":\"{}\"}}}}",
                escape(&state)
            ));
        }
        if matches!(method.as_str(), "session/prompt" | "session/new")
            && let Some(held_id) = held_auth_required.take()
        {
            response.push('\n');
            response.push_str(&format!(
                "{{\"jsonrpc\":\"2.0\",\"id\":{held_id},\"error\":{{\"code\":-32000,\"message\":\"Authentication required\"}}}}"
            ));
        }
        if writeln!(stdout, "{response}").is_err() || stdout.flush().is_err() {
            break;
        }
        if die_after_response_method.as_deref() == Some(method.as_str()) {
            std::process::exit(0);
        }
        if stall_after_method.as_deref() == Some(method.as_str()) {
            match &stall_after_method_until {
                Some(path) => {
                    while !std::path::Path::new(path).exists() {
                        std::thread::sleep(std::time::Duration::from_millis(10));
                    }
                }
                None => loop {
                    std::thread::sleep(std::time::Duration::from_secs(1));
                },
            }
        }
    }
    if ignore_stdin_eof {
        loop {
            std::thread::sleep(std::time::Duration::from_secs(1));
        }
    }
}

fn emit_scripted_prompt(
    stdout: &mut io::Stdout,
    _trace: Option<&str>,
    id: &str,
    session_id: &str,
    prompt_updates: &[String],
    prompt_stop_reason: &str,
    prompt_error: Option<&str>,
    prompt_delay_ms: u64,
    prompt_wait_for_cancel: bool,
    pending_prompts: &mut Vec<(String, String)>,
    remembered_terminal_id: Option<&str>,
    last_response: Option<&str>,
) -> Option<String> {
    for update in prompt_updates {
        let update = expand_placeholders(update, remembered_terminal_id, last_response);
        let frame = format!(
            "{{\"jsonrpc\":\"2.0\",\"method\":\"session/update\",\"params\":{{\"sessionId\":\"{}\",\"update\":{}}}}}",
            escape(session_id),
            update
        );
        if writeln!(stdout, "{frame}").is_err() || stdout.flush().is_err() {
            return None;
        }
    }
    if prompt_delay_ms > 0 && !prompt_wait_for_cancel && prompt_error.is_none() {
        std::thread::sleep(std::time::Duration::from_millis(prompt_delay_ms));
    }
    match prompt_error {
        Some(message) => Some(format!(
            "{{\"jsonrpc\":\"2.0\",\"id\":{id},\"error\":{{\"code\":-32000,\"message\":\"{}\"}}}}",
            escape(message)
        )),
        None if prompt_wait_for_cancel => {
            pending_prompts.push((id.to_string(), session_id.to_string()));
            None
        }
        None => Some(format!(
            "{{\"jsonrpc\":\"2.0\",\"id\":{id},\"result\":{{\"stopReason\":\"{}\"}}}}",
            escape(prompt_stop_reason)
        )),
    }
}

fn expand_placeholders(
    template: &str,
    remembered_terminal_id: Option<&str>,
    last_response: Option<&str>,
) -> String {
    let mut body = template.to_string();
    while let Some(start) = body.find("{{") {
        let rest = &body[start + 2..];
        let Some(end) = rest.find("}}") else {
            break;
        };
        let key = &rest[..end];
        let value = if key == "terminalId" || key == "last.terminalId" {
            remembered_terminal_id.map(str::to_string)
        } else if let Some(key) = key.strip_prefix("last.") {
            last_response.and_then(|line| string_field(line, key))
        } else {
            break;
        };
        let replacement = value.map(|value| escape(&value)).unwrap_or_default();
        body.replace_range(start..start + 2 + end + 2, &replacement);
    }
    body
}

fn expand_request_placeholders(
    template: &str,
    session_id: &str,
    request_id_token: Option<&str>,
    last_response: Option<&str>,
    remembered_terminal_id: Option<&str>,
    last_authenticate_id: Option<&str>,
    first_authenticate_id: Option<&str>,
) -> String {
    let mut body = template.replace("{{sessionId}}", &escape(session_id));
    let request_value = match request_id_token.map(str::trim) {
        Some(token) if !token.is_empty() => token.to_string(),
        _ => String::new(),
    };
    body = body.replace("{{requestId}}", &request_value);
    body = body.replace(
        "{{authenticateId}}",
        &escape(last_authenticate_id.unwrap_or_default()),
    );
    body = body.replace(
        "{{firstAuthenticateId}}",
        &escape(first_authenticate_id.unwrap_or_default()),
    );
    while let Some(start) = body.find("{{last.") {
        let rest = &body[start + 7..];
        let Some(end) = rest.find("}}") else {
            break;
        };
        let key = &rest[..end];
        let value = last_response
            .and_then(|line| string_field(line, key))
            .or_else(|| {
                (key == "terminalId")
                    .then(|| remembered_terminal_id.map(str::to_string))
                    .flatten()
            })
            .unwrap_or_default();
        let replacement = escape(&value);
        body.replace_range(start..start + 7 + end + 2, &replacement);
    }
    body
}

#[allow(clippy::too_many_arguments)] // the scripted client-request context rides the fixture dispatcher (#1598)
fn send_client_request(
    stdout: &mut io::Stdout,
    trace: Option<&str>,
    templates: &[String],
    index: usize,
    session_id: &str,
    last_response: Option<&str>,
    remembered_terminal_id: Option<&str>,
    request_id_token: Option<&str>,
    last_authenticate_id: Option<&str>,
    first_authenticate_id: Option<&str>,
    counter: &mut u64,
    pending: &mut HashMap<String, usize>,
) -> bool {
    let Some(template) = templates.get(index) else {
        return true;
    };
    let body = expand_request_placeholders(
        template,
        session_id,
        request_id_token,
        last_response,
        remembered_terminal_id,
        last_authenticate_id,
        first_authenticate_id,
    );
    let trimmed = body.trim();
    if !trimmed.starts_with('{') {
        return false;
    }
    *counter += 1;
    let id = format!("acp-client-{}", *counter);
    let frame = format!("{{\"jsonrpc\":\"2.0\",\"id\":\"{id}\",{}", &trimmed[1..]);
    record(trace, &format!("client_request {frame}"));
    if writeln!(stdout, "{frame}").is_err() || stdout.flush().is_err() {
        return false;
    }
    pending.insert(id, index);
    true
}

fn send_client_notification(
    stdout: &mut io::Stdout,
    trace: Option<&str>,
    template: &str,
    session_id: &str,
    request_id_token: Option<&str>,
    last_response: Option<&str>,
) -> bool {
    let body = expand_request_placeholders(
        template,
        session_id,
        request_id_token,
        last_response,
        None,
        None,
        None,
    );
    let trimmed = body.trim();
    if !trimmed.starts_with('{') {
        return false;
    }
    let frame = format!("{{\"jsonrpc\":\"2.0\",{}", &trimmed[1..]);
    record(trace, &format!("client_notification {frame}"));
    writeln!(stdout, "{frame}").is_ok() && stdout.flush().is_ok()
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

fn apply_row_overrides(
    row: &str,
    title_overrides: &HashMap<String, String>,
    updated_at_overrides: &HashMap<String, String>,
) -> String {
    let Some(session_id) = string_field(row, "sessionId") else {
        return row.to_string();
    };
    let mut updated = row.to_string();
    if let Some(title) = title_overrides.get(&session_id) {
        updated = replace_json_string_field(&updated, "title", title);
    }
    if let Some(updated_at) = updated_at_overrides.get(&session_id) {
        updated = replace_json_string_field(&updated, "updatedAt", updated_at);
    }
    updated
}

fn current_rfc3339_ms() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let duration = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    let seconds = duration.as_secs() as i64;
    let millis = duration.subsec_millis();
    let days = seconds.div_euclid(86_400);
    let day_seconds = seconds.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    let hour = day_seconds / 3_600;
    let minute = (day_seconds % 3_600) / 60;
    let second = day_seconds % 60;
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}Z")
}

fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let mut year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = mp + if mp < 10 { 3 } else { -9 };
    if month <= 2 {
        year += 1;
    }
    (year, month as u32, day as u32)
}

fn replace_json_string_field(row: &str, key: &str, value: &str) -> String {
    let pattern = format!("\"{key}\":");
    if let Some(start) = row.find(&pattern) {
        let bytes = row.as_bytes();
        let mut index = start + pattern.len();
        while index < bytes.len() && bytes[index].is_ascii_whitespace() {
            index += 1;
        }
        if index < bytes.len() && bytes[index] == b'"' {
            let value_start = index;
            index += 1;
            let mut escaped = false;
            while index < bytes.len() {
                if escaped {
                    escaped = false;
                } else if bytes[index] == b'\\' {
                    escaped = true;
                } else if bytes[index] == b'"' {
                    index += 1;
                    break;
                }
                index += 1;
            }
            return format!("{}\"{}\"{}", &row[..value_start], escape(value), &row[index..]);
        }
        if row[index..].starts_with("null") {
            return format!(
                "{}{}{}",
                &row[..index],
                format!("\"{}\"", escape(value)),
                &row[index + 4..]
            );
        }
    }
    if let Some(end) = row.rfind('}') {
        let prefix = &row[..end];
        let separator = if prefix.trim_end().ends_with('{') { "" } else { "," };
        return format!(
            "{prefix}{separator}\"{key}\":\"{}\"{}",
            escape(value),
            &row[end..]
        );
    }
    row.to_string()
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
