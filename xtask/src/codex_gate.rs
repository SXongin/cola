//! The Codex gate's shared scripts: the verdict parser (#530) — one
//! definition of "a complete review" (publication) and one of "the marker
//! stands on its own line" (approval), exercised against the shapes the live
//! gate has produced (plain, bolded, code span, CRLF, cut streams, quoted
//! markers) — and the linked-issue collector (#555), one definition of which
//! references the review prompt carries and how many of them it embeds. A
//! wiring check guards that the workflow actually uses both.
//!
//! Each script's single definition is the heredoc the workflow writes to
//! `$RUNNER_TEMP` at run time — never a file from the reviewed checkout, which
//! may predate it (#527 lost a completed review that way). These tests
//! extract those heredocs from `.github/workflows/codex-review.yml` and run
//! them, so the tested text and the executed text are one.

#[cfg(all(test, unix))]
mod tests {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;
    use std::process::{Command, Stdio};

    /// The workflow the gate reads its scripts from.
    fn workflow() -> String {
        std::fs::read_to_string(crate::repo_root().join(".github/workflows/codex-review.yml")).unwrap()
    }

    /// The body of `text`'s `<<'marker'` heredoc, up to its terminator line.
    /// The YAML block indents the body, which bash ignores, so the extracted
    /// text runs as-is.
    fn heredoc(text: &str, marker: &str) -> String {
        let opener = format!("<<'{marker}'");
        let lines = text
            .split(&opener)
            .nth(1)
            .unwrap_or_else(|| panic!("the workflow writes the {marker} heredoc"))
            .lines()
            .skip(1);
        let mut body = String::new();
        for line in lines {
            if line.trim() == marker {
                assert!(!body.is_empty(), "the {marker} heredoc has a body");
                return body;
            }
            body.push_str(line);
            body.push('\n');
        }
        panic!("the {marker} heredoc is terminated");
    }

    /// The verdict parser as the workflow writes it.
    fn verdict_script() -> String {
        heredoc(&workflow(), "VERDICT_SH")
    }

    /// The linked-issue collector as the workflow writes it.
    fn linked_issues_script() -> String {
        heredoc(&workflow(), "LINKED_ISSUES_SH")
    }

    /// The extracted parser, written once for all tests.
    fn parser_file() -> PathBuf {
        static PARSER: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
        PARSER
            .get_or_init(|| {
                let dir = temp_dir("parser");
                let file = dir.join("codex-verdict.sh");
                std::fs::write(&file, verdict_script()).unwrap();
                file
            })
            .clone()
    }

    /// The extracted collector, written once for all tests.
    fn linked_issues_file() -> PathBuf {
        static LINKED: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
        LINKED
            .get_or_init(|| {
                let dir = temp_dir("linked-issues");
                let file = dir.join("codex-linked-issues.sh");
                std::fs::write(&file, linked_issues_script()).unwrap();
                file
            })
            .clone()
    }

    /// Run `expr` with both extracted scripts sourced; stdout verbatim.
    fn run_raw(expr: &str) -> String {
        let script = parser_file();
        let linked = linked_issues_file();
        let out = Command::new("bash")
            .arg("-c")
            .arg(format!(
                ". '{}'; . '{}'; {expr}",
                script.display(),
                linked.display()
            ))
            .output()
            .expect("bash runs");
        assert!(
            out.status.success(),
            "bash failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    /// Run `expr` with both extracted scripts sourced and `input` on stdin;
    /// stdout verbatim.
    fn run_stdin(expr: &str, input: &str) -> String {
        let script = parser_file();
        let linked = linked_issues_file();
        let mut child = Command::new("bash")
            .arg("-c")
            .arg(format!(
                ". '{}'; . '{}'; {expr}",
                script.display(),
                linked.display()
            ))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("bash spawns");
        child
            .stdin
            .as_mut()
            .expect("stdin is piped")
            .write_all(input.as_bytes())
            .expect("stdin accepts the input");
        drop(child.stdin.take());
        let out = child.wait_with_output().expect("bash runs");
        assert!(
            out.status.success(),
            "bash failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("cola-codex-gate-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// The `run:` block of the step text `step`, de-indented the way YAML's
    /// block scalar indents it (bash ignores that indentation, so the body runs
    /// as-is).
    fn run_block(step: &str) -> String {
        let after = step
            .split_once("run: |\n")
            .unwrap_or_else(|| panic!("the step runs an inline script"))
            .1;
        let mut script = String::new();
        for line in after.lines() {
            if let Some(rest) = line.strip_prefix("          ") {
                script.push_str(rest);
                script.push('\n');
            } else if line.trim().is_empty() {
                script.push('\n');
            } else {
                break;
            }
        }
        assert!(!script.is_empty(), "the step's run block has a body");
        script
    }

    /// A one-shot HTTP stub: answers the first request on `listener` with
    /// `status` and `body`, and hands back the whole request it read (head and
    /// body), so the caller can assert on what the check actually sent.
    fn respond_once(
        listener: TcpListener,
        status: u16,
        body: &'static str,
    ) -> std::thread::JoinHandle<String> {
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("curl connects");
            let mut request = Vec::new();
            let mut buf = [0u8; 1024];
            loop {
                let read = stream.read(&mut buf).expect("the request reads");
                if read == 0 {
                    break;
                }
                request.extend_from_slice(&buf[..read]);
                let text = String::from_utf8_lossy(&request);
                if let Some(head_end) = text.find("\r\n\r\n") {
                    let declared: usize = text[..head_end]
                        .lines()
                        .find_map(|line| {
                            line.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .map(|value| value.trim().parse().expect("a numeric length"))
                        })
                        .unwrap_or(0);
                    if request.len() >= head_end + 4 + declared {
                        break;
                    }
                }
            }
            let reason = if status == 200 { "OK" } else { "Unauthorized" };
            write!(
                stream,
                "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\n\
                 Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .expect("the response writes");
            String::from_utf8_lossy(&request).into_owned()
        })
    }

    /// A one-shot HTTP stub whose response promises more body than it sends
    /// and closes, so curl fails the transfer after the headers were read.
    fn respond_cut(listener: TcpListener, status: u16) -> std::thread::JoinHandle<()> {
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("curl connects");
            let mut head = String::new();
            let mut buf = [0u8; 1024];
            while !head.contains("\r\n\r\n") {
                let read = stream.read(&mut buf).expect("the request reads");
                if read == 0 {
                    break;
                }
                head.push_str(&String::from_utf8_lossy(&buf[..read]));
            }
            let reason = if status == 200 {
                "OK"
            } else {
                "Service Unavailable"
            };
            write!(
                stream,
                "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\n\
                 Content-Length: 400\r\nConnection: close\r\n\r\n{{\"error\":{{\"mess"
            )
            .expect("the partial response writes");
        })
    }

    /// Run the workflow's credential check against `endpoint`. The stubs live
    /// on loopback, so the harness bypasses any proxy the host sets — the
    /// workflow itself must keep curl's normal proxy handling.
    fn run_credential_check(endpoint: &str) -> std::process::Output {
        run_credential_check_with(endpoint, "test-key")
    }

    /// Run the workflow's credential check against `endpoint` with `key`.
    fn run_credential_check_with(endpoint: &str, key: &str) -> std::process::Output {
        let workflow = workflow();
        let script = run_block(step(&workflow, "Check the gate credential"));
        // A directory per call: the tests run in parallel, and each run writes
        // `gate-preflight.json` into it.
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "cola-codex-gate-credential-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        Command::new("bash")
            .arg("-c")
            .arg(script)
            .env("RUNNER_TEMP", dir)
            .env("GATE_ENDPOINT", endpoint)
            .env("GATE_MODEL", "test-model")
            .env("GATE_KEY", key)
            .env("no_proxy", "*")
            .env("NO_PROXY", "*")
            .output()
            .expect("bash runs")
    }

    fn verdict_of(content: &str) -> String {
        let dir = temp_dir("verdict");
        let file = dir.join("codex-output.md");
        std::fs::write(&file, content).unwrap();
        let out = run_raw(&format!("codex_verdict_of_file '{}'", file.display()));
        let _ = std::fs::remove_dir_all(&dir);
        out.trim().to_string()
    }

    fn strict_verdict_of(line: &str) -> String {
        run_raw(&format!("codex_strict_verdict_of_line '{}'", line))
            .trim()
            .to_string()
    }

    #[test]
    fn the_verdict_is_read_from_the_last_non_blank_line() {
        for (content, want) in [
            ("body\nCODEX_REVIEW_VERDICT: PASS\n", "PASS"),
            ("body\nCODEX_REVIEW_VERDICT: FAIL\n", "FAIL"),
            ("body\nCODEX_REVIEW_VERDICT: PASS\n\n\n", "PASS"),
            ("body\r\nCODEX_REVIEW_VERDICT: PASS\r\n", "PASS"),
            ("closing note. **CODEX_REVIEW_VERDICT: FAIL**", "FAIL"),
            ("closing note. `CODEX_REVIEW_VERDICT: PASS`", "PASS"),
            ("", ""),
            ("   \n\t\n", ""),
            ("prose with no verdict\n", ""),
            ("CODEX_REVIEW_VERDICT: PASS and then prose\n", ""),
            ("CODEX_REVIEW_VERDICT: PASS.\n", ""),
        ] {
            assert_eq!(verdict_of(content), want, "content: {content:?}");
        }
    }

    #[test]
    fn the_approval_marker_must_stand_on_its_own_line() {
        for (line, want) in [
            ("CODEX_REVIEW_VERDICT: PASS", "PASS"),
            ("CODEX_REVIEW_VERDICT: FAIL", "FAIL"),
            ("**CODEX_REVIEW_VERDICT: PASS**", "PASS"),
            ("`CODEX_REVIEW_VERDICT: FAIL`", "FAIL"),
            ("  CODEX_REVIEW_VERDICT: PASS  ", "PASS"),
            // The false-approval case the #531 review raised: a review that
            // quotes a PASS marker while blocking the change must not approve.
            (
                "This review is blocked; the quoted footer is **CODEX_REVIEW_VERDICT: PASS**",
                "",
            ),
            ("CODEX_REVIEW_VERDICT: PASS and then prose", ""),
            ("CODEX_REVIEW_VERDICT: PASS.", ""),
            ("no marker at all", ""),
        ] {
            assert_eq!(strict_verdict_of(line), want, "line: {line:?}");
        }
    }

    #[test]
    fn the_trim_keeps_the_verdict_as_the_final_line() {
        let dir = temp_dir("trim");
        let file = dir.join("output.md");
        std::fs::write(&file, "body\n**CODEX_REVIEW_VERDICT: PASS**\r\n\r\n").unwrap();
        let trimmed = run_raw(&format!("codex_trim_trailing_blanks '{}'", file.display()));
        let lines: Vec<&str> = trimmed.lines().collect();
        assert_eq!(lines.len(), 2, "trailing CRLF blanks dropped: {trimmed:?}");
        assert_eq!(lines.last().copied().unwrap(), "**CODEX_REVIEW_VERDICT: PASS**");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn linked_issue_refs_come_from_body_keywords_and_commit_trailers() {
        for (input, want) in [
            ("Closes #545\n", "545"),
            ("Fixes: #12\n", "12"),
            ("Resolves #7.\n", "7"),
            ("Refs: #571\n", "571"),
            ("Part of #123\n", "123"),
            ("closes #10, closes #11\n", "10\n11"),
            // The keyword must abut the number: prose around it does not count.
            ("Closes the gap of #545\n", ""),
            ("no reference here\n", ""),
        ] {
            assert_eq!(
                run_stdin("codex_issue_refs_stdin", input).trim(),
                want,
                "input: {input:?}"
            );
        }
    }

    /// GitHub fills a PR body from the template, so the template's own text is
    /// collector input: a worked example would be read as this PR's reference,
    /// seed an unrelated issue as the review's spec, and satisfy the
    /// no-reference failure the collector exists to raise (#555). The template
    /// therefore spells its examples `#N`, and this pins that.
    #[test]
    fn the_pr_template_seeds_no_issue_reference() {
        let template =
            std::fs::read_to_string(crate::repo_root().join(".github/pull_request_template.md")).unwrap();
        assert_eq!(
            run_stdin("codex_issue_refs_stdin", &template).trim(),
            "",
            "the PR template must not carry a reference the collector picks up"
        );
    }

    #[test]
    fn linked_issue_refs_are_deduplicated_in_first_seen_order() {
        let out = run_stdin(
            "codex_issue_refs_stdin",
            "Closes #545\nRefs: #571\n\nCloses #545\nFixes #12\nRefs: #571\n",
        );
        assert_eq!(out.trim(), "545\n571\n12");
    }

    #[test]
    fn references_beyond_the_embed_cap_are_listed_for_the_prompt() {
        let out = run_stdin(
            "CODEX_MAX_LINKED_ISSUES=2; codex_issue_refs_overflow_stdin",
            "1\n2\n3\n4\n",
        );
        assert_eq!(out.trim(), "3\n4");
    }

    #[test]
    fn the_embed_cap_defaults_to_eight() {
        assert_eq!(run_raw(r#"printf '%s\n' "$CODEX_MAX_LINKED_ISSUES""#).trim(), "8");
    }

    #[test]
    fn the_gate_checks_its_credential_before_codex_runs() {
        let workflow = workflow();
        // A dead key must name itself (#776): the preflight runs before the
        // sandboxed run, reads the same endpoint/model the action does, and
        // fails on anything but 200.
        let check = step(&workflow, "Check the gate credential");
        for needle in [
            "$GATE_KEY",
            "$GATE_ENDPOINT",
            "$GATE_MODEL",
            "%{http_code}",
            // The bound: without it a stalled endpoint holds the run until the
            // job's own timeout.
            "--max-time 30",
            "exit 1",
        ] {
            assert!(check.contains(needle), "the credential check must use {needle}");
        }
        let check_at = workflow.find("- name: Check the gate credential").unwrap();
        let codex_at = workflow.find("- name: Run Codex (read-only)").unwrap();
        assert!(
            check_at < codex_at,
            "the credential check must precede the Codex run"
        );
        // One definition of the provider, shared by the check and the action:
        // the job env declares both (six-space indentation — a step env would
        // be deeper), and the action steps read the declarations.
        for declared in ["\n      GATE_ENDPOINT: ", "\n      GATE_MODEL: "] {
            assert!(workflow.contains(declared), "the job env must declare {declared}");
        }
        assert!(
            workflow.contains("responses-api-endpoint: ${{ env.GATE_ENDPOINT }}"),
            "the Codex step must read the shared endpoint"
        );
        assert!(
            workflow.contains("model: ${{ env.GATE_MODEL }}"),
            "the Codex step must read the shared model"
        );
        // The DEFAULTS move with the workflow's own comment (they are provider
        // configuration, not an ADR pin), and this pins them so a revert cannot
        // leave the suite green: the gate's endpoint, its model, and the ONE
        // secret both halves read — a preflight on one key with the action on
        // another would pass the check and 401 only when Codex runs. The
        // repository `vars` override the defaults, so the provider can be
        // switched from settings without editing the workflow.
        assert!(
            workflow.contains(
                "GATE_ENDPOINT: ${{ vars.GATE_ENDPOINT || 'https://opencode.ai/zen/go/v1/responses' }}"
            ),
            "the gate's default endpoint must be OpenCode Go's Responses lane, overridable by vars.GATE_ENDPOINT"
        );
        assert!(
            workflow.contains("GATE_MODEL: ${{ vars.GATE_MODEL || 'gpt-6-luna' }}"),
            "the gate's default model must be gpt-6-luna, overridable by vars.GATE_MODEL"
        );
        let key_reads = workflow
            .matches("secrets.GATE_KEY || secrets.OPENCODE_API_KEY")
            .count();
        assert_eq!(
            key_reads, 2,
            "the preflight and the action must read the same key (GATE_KEY, else OPENCODE_API_KEY)"
        );
        assert!(
            workflow.contains("GATE_KEY (or OPENCODE_API_KEY) is empty"),
            "the empty-key message must name the secrets it wants"
        );
        // The action's `drop-sudo` fails on the ubuntu-26.04 image (2026-11-01),
        // so the job runs on the image that still works.
        assert!(
            workflow.contains("\n    runs-on: ubuntu-24.04\n"),
            "the gate must run on the image its sandbox works on"
        );
        // The key must not ride the command line: curl reads it from a config
        // file the step removes.
        assert!(
            !check.contains(r#"-H "Authorization"#),
            "the key must not be passed in argv"
        );
        assert!(
            check.contains(r#"-K "$curl_config""#),
            "curl must read the key from the config file"
        );
    }

    #[test]
    fn the_credential_check_fails_on_a_dead_key_and_names_it() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let request = respond_once(
            listener,
            401,
            r#"{"error":{"message":"This API key has expired."}}"#,
        );
        let out = run_credential_check(&format!("http://{addr}/v1/responses"));
        let log = String::from_utf8_lossy(&out.stdout);
        assert!(!out.status.success(), "a 401 must fail the step");
        assert!(log.contains("HTTP 401"), "the step must name the status: {log}");
        assert!(
            log.contains(&addr.to_string()),
            "the step must name the endpoint: {log}"
        );
        assert!(
            log.contains("This API key has expired."),
            "the step must carry the body, so the reason is the upstream's: {log}"
        );
        let seen = request.join().unwrap();
        assert!(
            seen.contains("Authorization: Bearer test-key"),
            "the step must send the workflow's key"
        );
        // The Go lane requires its session header (400 `MissingSessionID`
        // without one), so the probe sends it; a lane that rejects an unknown
        // header is a workflow change, not a repository-settings switch.
        assert!(
            seen.to_lowercase()
                .contains("x-opencode-session: cola-codex-gate-preflight"),
            "the probe must send the Go lane's session header: {seen}"
        );
        for field in [
            r#""model":"test-model""#,
            r#""input":"ping""#,
            r#""max_output_tokens":16"#,
        ] {
            assert!(seen.contains(field), "the probe must send {field}: {seen}");
        }
    }

    #[test]
    fn the_credential_check_refuses_an_empty_key() {
        let out = run_credential_check_with("http://127.0.0.1:1/v1/responses", "");
        let log = String::from_utf8_lossy(&out.stdout);
        assert!(!out.status.success(), "an empty key must fail the step");
        assert!(
            log.contains("GATE_KEY (or OPENCODE_API_KEY) is empty"),
            "the step must name the missing secret: {log}"
        );
    }

    #[test]
    fn the_credential_check_names_an_unreachable_endpoint() {
        // Bind and drop, so the port is closed: curl records no status and
        // exits on the connection failure, which is a different report from an
        // endpoint that answered with a status.
        let addr = {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            listener.local_addr().unwrap()
        };
        let out = run_credential_check(&format!("http://{addr}/v1/responses"));
        let log = String::from_utf8_lossy(&out.stdout);
        assert!(
            !out.status.success(),
            "an unreachable endpoint must fail the step"
        );
        assert!(
            log.contains("could not reach") && log.contains(&addr.to_string()),
            "the transport failure must name the endpoint: {log}"
        );
    }

    #[test]
    fn the_credential_check_passes_on_a_200() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let request = respond_once(listener, 200, r#"{"id":"resp_test","status":"incomplete"}"#);
        let out = run_credential_check(&format!("http://{addr}/v1/responses"));
        assert!(
            out.status.success(),
            "a 200 must pass, whatever the answer's status: {}",
            String::from_utf8_lossy(&out.stdout)
        );
        assert!(request.join().unwrap().starts_with("POST /v1/responses"));
    }

    #[test]
    fn the_credential_check_fails_when_a_200_body_is_cut() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let stub = respond_cut(listener, 200);
        let out = run_credential_check(&format!("http://{addr}/v1/responses"));
        let log = String::from_utf8_lossy(&out.stdout);
        stub.join().unwrap();
        assert!(
            !out.status.success(),
            "a 200 whose body never completed is not a healthy credential: {log}"
        );
        assert!(
            log.contains("HTTP 200"),
            "the cut response still names the status it sent: {log}"
        );
    }

    #[test]
    fn the_credential_check_keeps_the_status_when_the_body_is_cut() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let stub = respond_cut(listener, 503);
        let out = run_credential_check(&format!("http://{addr}/v1/responses"));
        let log = String::from_utf8_lossy(&out.stdout);
        stub.join().unwrap();
        assert!(!out.status.success(), "a 503 must fail the step");
        assert!(
            log.contains("HTTP 503"),
            "a cut body must not hide the status the endpoint sent: {log}"
        );
        assert!(
            !log.contains("could not reach"),
            "the endpoint was reached, so the failure is not a transport one: {log}"
        );
    }

    #[test]
    fn the_workflow_uses_the_shared_scripts() {
        let workflow = workflow();
        // The Codex step itself, asserted as properties rather than as one
        // reviewed version. The build must stay on a full commit SHA (a tag can
        // be re-pointed under us), keep the bound and `continue-on-error` that
        // let the post step publish a review Codex already wrote (#530), and
        // never return to a release the gate retired. Pinning the SHA itself
        // made every Dependabot bump red — including bumps that only fixed
        // things — while a leftover comment in the step still satisfied it.
        //
        // The step cap was raised from 12 to 30 minutes so a large diff plus
        // its embedded linked issues can finish (a 44-commit PR timed out at
        // 12m15s), then to 45 for an 18k-line spec branch whose review needed
        // more than 30 (2026-11-07: a run produced no output at the old cap);
        // it stays well inside the job's own cap, which is what keeps a hang
        // from burning the job.
        let codex = step(&workflow, "Run Codex (read-only)");
        for needle in ["continue-on-error: true", "timeout-minutes: 45"] {
            assert!(codex.contains(needle), "the Codex step must keep {needle}");
        }
        // `openai/codex-action@<40 lowercase hex> # vX.Y.Z`
        let pin = uses_line(codex, "openai/codex-action");
        check_pin(pin).unwrap();
        // The post step publishes only complete reviews, through the parser
        // the workflow itself wrote (never a file from the reviewed tree).
        let post = step(&workflow, "Post the review as a comment");
        assert!(
            post.contains(r#". "$RUNNER_TEMP/codex-verdict.sh""#),
            "the post step must source the parser the workflow wrote"
        );
        for function in ["codex_verdict_of_file", "codex_trim_trailing_blanks"] {
            assert!(post.contains(function), "the post step must use {function}");
        }
        // The approve step reads the verdict strictly: only a marker on its
        // own line approves, never the publication parser (fail-closed).
        let approve = step(&workflow, "Approve when the verdict is clean");
        assert!(
            approve.contains(r#". "$RUNNER_TEMP/codex-verdict.sh""#),
            "the approve step must source the parser the workflow wrote"
        );
        for function in ["codex_last_line_stdin", "codex_strict_verdict_of_line"] {
            assert!(approve.contains(function), "the approve step must use {function}");
        }
        assert!(
            !approve.contains("codex_verdict_of_line"),
            "approval must not use the publication parser"
        );
        // Both scripts are written by the workflow itself (the heredocs
        // `verdict_script` and `linked_issues_script` extract); a tree-file
        // source is the bug #527 hit.
        let write = step(&workflow, "Write the workflow scripts");
        for marker in ["VERDICT_SH", "LINKED_ISSUES_SH"] {
            assert!(write.contains(marker), "the workflow must write its own {marker}");
        }
        // The prompt step fetches every linked issue through the collector the
        // workflow wrote, from the body and the commits (#555).
        let prompt = step(&workflow, "Build the review prompt");
        assert!(
            prompt.contains(r#". "$RUNNER_TEMP/codex-linked-issues.sh""#),
            "the prompt step must source the collector the workflow wrote"
        );
        for function in ["codex_issue_refs_stdin", "codex_issue_refs_overflow_stdin"] {
            assert!(prompt.contains(function), "the prompt step must use {function}");
        }
        assert!(
            prompt.contains("git log --format=%B"),
            "the prompt step must read the commits' refs too (#555)"
        );
        // A non-PASS verdict fails the check so `gh pr checks` mirrors the
        // verdict (#555); the approval itself stays fail-closed.
        assert!(
            approve.contains("exit 1"),
            "a non-PASS verdict must fail the approve step (#555)"
        );
    }

    #[test]
    fn the_gate_triggers_on_ready_pushes_and_skips_drafts() {
        let workflow = workflow();
        let trigger = workflow
            .split("on:\n")
            .nth(1)
            .and_then(|rest| rest.split("\nconcurrency:").next())
            .expect("the workflow declares its pull_request triggers");
        let types = trigger
            .lines()
            .find_map(|line| line.trim().strip_prefix("types:"))
            .expect("the trigger types are declared");
        assert_eq!(
            types.trim(),
            "[opened, synchronize, reopened, ready_for_review, edited]",
            "ready pushes get a new round while the job condition skips drafts"
        );
        let job = workflow
            .split("jobs:\n")
            .nth(1)
            .expect("the workflow declares its review job");
        assert!(
            job.contains("github.event.pull_request.draft == false"),
            "the review job must skip draft PRs so WIP pushes spend no round"
        );
        let guard = step(&workflow, "Skip a head that already has a Codex review");
        for needle in [
            "id: head_review",
            "REVIEWED_SHA: ${{ github.event.pull_request.head.sha }}",
            "github-actions[bot]",
            "## Codex review\\n\\n_Reviewed commit: `",
            "skip=true",
            "GITHUB_OUTPUT",
        ] {
            assert!(guard.contains(needle), "the head-review guard must use {needle}");
        }
        let guard_at = workflow
            .find("- name: Skip a head that already has a Codex review")
            .unwrap();
        let checkout_at = workflow.find("- name: Check out the reviewed head").unwrap();
        assert!(
            guard_at < checkout_at,
            "the guard must run before checkout and Codex"
        );
        for name in [
            "Check out the reviewed head",
            "Build the review prompt",
            "Check the gate credential",
            "Run Codex (read-only)",
            "Post the review as a comment",
        ] {
            let body = step(&workflow, name);
            assert!(
                body.contains("if: steps.head_review.outputs.skip != 'true'"),
                "the {name} step must be skipped when the head already has a review"
            );
        }
    }

    fn run_head_review_guard(comments: &str, sha: &str) -> String {
        let workflow = workflow();
        let script = run_block(step(&workflow, "Skip a head that already has a Codex review"));
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "cola-codex-head-review-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let bin = dir.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let gh = bin.join("gh");
        std::fs::write(&gh, "#!/bin/sh\ncat \"$STUB_COMMENTS\"\n").unwrap();
        let mut perms = std::fs::metadata(&gh).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&gh, perms).unwrap();
        let comments_path = dir.join("comments.json");
        std::fs::write(&comments_path, comments).unwrap();
        let output_path = dir.join("github-output");
        std::fs::write(&output_path, "").unwrap();
        let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap_or_default());
        let out = Command::new("bash")
            .arg("-c")
            .arg(script)
            .env("PATH", path)
            .env("STUB_COMMENTS", &comments_path)
            .env("GITHUB_REPOSITORY", "owner/repo")
            .env("PR", "1")
            .env("REVIEWED_SHA", sha)
            .env("GITHUB_OUTPUT", &output_path)
            .output()
            .expect("bash runs");
        assert!(
            out.status.success(),
            "the head-review guard failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let written = std::fs::read_to_string(&output_path).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        written
    }

    fn run_approve_step(
        comment_body: &str,
        head: &str,
        event_sha: &str,
        reviews: &str,
    ) -> (bool, String, String) {
        let workflow = workflow();
        let script = run_block(step(&workflow, "Approve when the verdict is clean"));
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "cola-codex-approve-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let runner_temp = dir.join("temp");
        std::fs::create_dir_all(&runner_temp).unwrap();
        std::fs::copy(parser_file(), runner_temp.join("codex-verdict.sh")).unwrap();
        let bin = dir.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let gh = bin.join("gh");
        let stub = r#"#!/bin/sh
case "$1" in
  pr) echo "failed to run git: fatal: not a git repository" >&2; exit 1 ;;
  api)
    case "$*" in
      *"-X POST"*) printf '%s\n' "$*" >> "$STUB_LOG"; printf '{"id":123}\n' ;;
      *"/reviews?per_page=100"*) cat "$STUB_REVIEWS_FILE" ;;
      *"/comments/"*) cat "$STUB_BODY_FILE" ;;
      *"/pulls/1 --jq .head.sha"*) printf '%s\n' "$STUB_HEAD" ;;
      *) printf '[]\n' ;;
    esac ;;
esac
"#;
        std::fs::write(&gh, stub).unwrap();
        let mut perms = std::fs::metadata(&gh).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&gh, perms).unwrap();
        let body_path = dir.join("body.md");
        std::fs::write(&body_path, comment_body).unwrap();
        let reviews_path = dir.join("reviews.json");
        std::fs::write(&reviews_path, reviews).unwrap();
        let log_path = dir.join("gh.log");
        std::fs::write(&log_path, "").unwrap();
        let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap_or_default());
        let out = Command::new("bash")
            .arg("-c")
            .arg(script)
            .current_dir(&dir)
            .env("PATH", path)
            .env("RUNNER_TEMP", &runner_temp)
            .env("GITHUB_REPOSITORY", "owner/repo")
            .env("PR", "1")
            .env("COMMENT_ID", "7")
            .env("REVIEWED_SHA", event_sha)
            .env("STUB_HEAD", head)
            .env("STUB_BODY_FILE", &body_path)
            .env("STUB_REVIEWS_FILE", &reviews_path)
            .env("STUB_LOG", &log_path)
            .output()
            .expect("bash runs");
        let log = std::fs::read_to_string(&log_path).unwrap_or_default();
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        let _ = std::fs::remove_dir_all(&dir);
        (out.status.success(), log, stderr)
    }

    #[test]
    fn the_approve_step_approves_a_pass_review() {
        let sha = "1111111111111111111111111111111111111111";
        let body = format!("## Codex review\n\n_Reviewed commit: `{sha}`._\n\nCODEX_REVIEW_VERDICT: PASS\n");
        let (ok, log, stderr) = run_approve_step(&body, sha, sha, "[]\n");
        assert!(ok, "a PASS review must approve: {stderr}");
        assert!(
            log.contains("-X POST") && log.contains(&format!("commit_id={sha}")),
            "approval must post on the reviewed commit: {log}"
        );
    }

    #[test]
    fn the_approve_step_is_idempotent_for_an_existing_approval() {
        let sha = "1111111111111111111111111111111111111111";
        let body = format!("## Codex review\n\n_Reviewed commit: `{sha}`._\n\nCODEX_REVIEW_VERDICT: PASS\n");
        let reviews = format!(
            "[{{\"id\":55,\"state\":\"APPROVED\",\"commit_id\":\"{sha}\",\"user\":{{\"login\":\"github-actions[bot]\"}}}}]\n"
        );
        let (ok, log, stderr) = run_approve_step(&body, sha, sha, &reviews);
        assert!(ok, "an existing approval is success: {stderr}");
        assert!(
            log.trim().is_empty(),
            "a head already approved by the bot must not post again: {log}"
        );
    }

    #[test]
    fn the_approve_step_rejects_a_fail_verdict() {
        let sha = "1111111111111111111111111111111111111111";
        let body = format!("## Codex review\n\n_Reviewed commit: `{sha}`._\n\nCODEX_REVIEW_VERDICT: FAIL\n");
        let (ok, log, _) = run_approve_step(&body, sha, sha, "[]\n");
        assert!(!ok, "a FAIL review must fail the check");
        assert!(log.trim().is_empty(), "a FAIL review must not approve: {log}");
    }

    #[test]
    fn the_head_review_guard_skips_a_reviewed_head() {
        let sha = "1111111111111111111111111111111111111111";
        let reviewed = format!(
            "[{{\"user\":{{\"login\":\"github-actions[bot]\"}},\"id\":7,\"body\":\"## Codex review\\n\\n_Reviewed commit: `{sha}`._\\n\\nCODEX_REVIEW_VERDICT: PASS\"}}]"
        );
        let output = run_head_review_guard(&reviewed, sha);
        assert!(
            output.contains("skip=true"),
            "a head with a posted Codex review must be skipped"
        );
        assert!(
            output.contains("comment_id=7"),
            "the guard must hand the existing comment to the approval step: {output}"
        );
        let fresh = run_head_review_guard(&reviewed, "2222222222222222222222222222222222222222");
        assert!(
            fresh.contains("skip=false"),
            "a new head must run even when another head has a review"
        );
        assert!(
            fresh.contains("comment_id=\n"),
            "a fresh head must not reuse another head's comment: {fresh}"
        );
    }

    #[test]
    fn the_gate_reuses_a_posted_review_to_finish_approval() {
        let workflow = workflow();
        let write = step(&workflow, "Write the workflow scripts");
        assert!(
            !write.contains("if: steps.head_review.outputs.skip"),
            "the verdict script must still be written so a skipped run can approve its existing review"
        );
        let approve = step(&workflow, "Approve when the verdict is clean");
        assert!(
            !approve.contains("if: steps.head_review.outputs.skip"),
            "approval must run when the head guard skipped the re-review"
        );
        assert!(
            approve
                .contains("steps.review-comment.outputs.comment_id || steps.head_review.outputs.comment_id"),
            "approval must fall back to the reviewed head's existing comment"
        );
        assert!(
            !approve.contains("gh pr view"),
            "approval runs without a checkout when a head review is reused; read the head through the API"
        );
    }

    #[test]
    fn the_head_review_guard_ignores_quoted_or_spoofed_markers() {
        let sha = "1111111111111111111111111111111111111111";
        // Another comment can quote the marker, with or without the heading,
        // and even a bot comment with the heading but not the posted prefix
        // must not suppress the review.
        for comments in [
            format!(
                "[{{\"user\":{{\"login\":\"author\"}},\"id\":8,\"body\":\"## Codex review\\n\\n_Reviewed commit: `{sha}`._\\n\\nlooks reviewed\"}}]"
            ),
            format!(
                "[{{\"user\":{{\"login\":\"author\"}},\"id\":9,\"body\":\"> _Reviewed commit: `{sha}`._\"}}]"
            ),
            format!(
                "[{{\"user\":{{\"login\":\"github-actions[bot]\"}},\"id\":10,\"body\":\"## Codex review\\n\\nQuoted _Reviewed commit: `{sha}`._\"}}]"
            ),
        ] {
            assert!(
                run_head_review_guard(&comments, sha).contains("skip=false"),
                "a quoted or spoofed marker must not suppress the review: {comments}"
            );
        }
    }

    #[test]
    fn the_gate_pins_checkout_and_publication_to_the_event_head() {
        let workflow = workflow();
        let checkout = step(&workflow, "Check out the reviewed head");
        assert!(
            checkout.contains("ref: ${{ github.event.pull_request.head.sha }}"),
            "checkout must pin the event head SHA, not the mutable PR ref"
        );
        assert!(
            !checkout.contains("refs/pull/"),
            "a racing push must not change the reviewed commit"
        );
        let post = step(&workflow, "Post the review as a comment");
        assert!(
            post.contains("REVIEWED_SHA: ${{ github.event.pull_request.head.sha }}"),
            "the post step must know the event head SHA"
        );
        assert!(
            post.contains(r#"if [ "$reviewed" != "$REVIEWED_SHA" ]; then"#),
            "a checkout that is not the event head must refuse to publish"
        );
        assert!(
            post.contains("gh api -X DELETE") && post.contains("while posting; deleted review comment"),
            "a head that moves before the comment POST must have the stale comment deleted"
        );
    }

    fn run_post_step(race_head: Option<&str>) -> (bool, String, String, String) {
        let workflow = workflow();
        let script = run_block(step(&workflow, "Post the review as a comment"));
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "cola-codex-post-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let repo = dir.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        for args in [
            vec!["init", "-q"],
            vec!["config", "user.email", "test@example.com"],
            vec!["config", "user.name", "test"],
        ] {
            assert!(
                Command::new("git")
                    .args(&args)
                    .current_dir(&repo)
                    .status()
                    .unwrap()
                    .success()
            );
        }
        std::fs::write(repo.join("file"), "x").unwrap();
        assert!(
            Command::new("git")
                .args(["add", "file"])
                .current_dir(&repo)
                .status()
                .unwrap()
                .success()
        );
        assert!(
            Command::new("git")
                .args(["commit", "-q", "-m", "test"])
                .current_dir(&repo)
                .status()
                .unwrap()
                .success()
        );
        let actual = String::from_utf8(
            Command::new("git")
                .args(["rev-parse", "HEAD"])
                .current_dir(&repo)
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap();
        let actual = actual.trim();
        std::fs::write(repo.join("codex-output.md"), "ok\nCODEX_REVIEW_VERDICT: PASS\n").unwrap();
        let runner_temp = dir.join("temp");
        std::fs::create_dir_all(&runner_temp).unwrap();
        std::fs::copy(parser_file(), runner_temp.join("codex-verdict.sh")).unwrap();
        let bin = dir.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let gh = bin.join("gh");
        let stub = r#"#!/bin/sh
case "$1" in
  pr)
    n=0
    [ -f "$STUB_COUNT" ] && n=$(cat "$STUB_COUNT")
    n=$((n + 1))
    printf '%s\n' "$n" > "$STUB_COUNT"
    sed -n "${n}p" "$STUB_HEADS"
    ;;
  api)
    case "$*" in
      *"-X DELETE"*) printf '%s\n' "$*" >> "$STUB_LOG" ;;
      *"-F body=@comment.md"*) printf '%s\n' "$*" >> "$STUB_LOG"; printf '999\n' ;;
    esac ;;
esac
"#;
        std::fs::write(&gh, stub).unwrap();
        let mut perms = std::fs::metadata(&gh).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&gh, perms).unwrap();
        let heads_path = dir.join("heads");
        let heads_text = match race_head {
            Some(head) => format!("{actual}\n{head}\n"),
            None => format!("{actual}\n{actual}\n"),
        };
        std::fs::write(&heads_path, &heads_text).unwrap();
        let log_path = dir.join("gh.log");
        std::fs::write(&log_path, "").unwrap();
        let output_path = dir.join("github-output");
        std::fs::write(&output_path, "").unwrap();
        let summary_path = dir.join("summary");
        std::fs::write(&summary_path, "").unwrap();
        let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap_or_default());
        let out = Command::new("bash")
            .arg("-c")
            .arg(script)
            .current_dir(&repo)
            .env("PATH", path)
            .env("RUNNER_TEMP", &runner_temp)
            .env("GITHUB_STEP_SUMMARY", &summary_path)
            .env("GITHUB_OUTPUT", &output_path)
            .env("GITHUB_REPOSITORY", "owner/repo")
            .env("PR", "1")
            .env("CODEX_OUTCOME", "success")
            .env("REVIEWED_SHA", actual)
            .env("STUB_HEADS", &heads_path)
            .env("STUB_COUNT", dir.join("count"))
            .env("STUB_LOG", &log_path)
            .output()
            .expect("bash runs");
        let log = std::fs::read_to_string(&log_path).unwrap_or_default();
        let output = std::fs::read_to_string(&output_path).unwrap_or_default();
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        let _ = std::fs::remove_dir_all(&dir);
        (out.status.success(), log, output, stderr)
    }

    #[test]
    fn the_post_step_posts_the_review_when_the_head_stays() {
        let (ok, log, output, stderr) = run_post_step(None);
        assert!(ok, "a stable head must post its review: {stderr}");
        assert!(
            log.contains("-F body=@comment.md") && !log.contains("-X DELETE"),
            "the review comment must be posted and kept: {log}"
        );
        assert!(
            output.contains("comment_id=999"),
            "the posted comment id must reach the approval step: {output}"
        );
    }

    #[test]
    fn the_post_step_deletes_a_review_when_the_head_moves_while_posting() {
        let (ok, log, output, stderr) = run_post_step(Some("moved"));
        assert!(!ok, "a head moved during the POST must fail the step: {stderr}");
        assert!(
            log.contains("-X DELETE") && log.contains("repos/owner/repo/issues/comments/999"),
            "the stale review comment must be deleted: {log}"
        );
        assert!(
            !output.contains("comment_id="),
            "a deleted comment must not be handed to approval: {output}"
        );
    }

    /// The YAML text of the step named `name`, up to the next step.
    fn step<'a>(workflow: &'a str, name: &str) -> &'a str {
        workflow
            .split(&format!("- name: {name}"))
            .nth(1)
            .and_then(|rest| rest.split("\n      - ").next())
            .unwrap_or_else(|| panic!("the {name} step exists"))
    }

    /// The step's pinned ref for `action` — everything after `uses: action@`,
    /// its release comment included.
    fn uses_line<'a>(step: &'a str, action: &str) -> &'a str {
        let prefix = format!("uses: {action}@");
        step.lines()
            .find_map(|line| line.trim().strip_prefix(&prefix))
            .unwrap_or_else(|| panic!("the step uses {action}"))
    }

    /// The releases the gate must never return to. v1.12 handed the runner's
    /// descriptors to the whole Codex process tree and waited for them to
    /// close — the #150/#169 stdio hang that burned a finished review (#530).
    /// Keyed by SHA, so a comment cannot launder it.
    const RETIRED_PINS: [&str; 1] = [
        "86365089eb2b84e0a8fb0717b304f8bdcb13b20e", // v1.12
    ];

    /// Validate a pinned ref against the Codex step's contract: a full
    /// lowercase commit SHA (a tag can be re-pointed under us), its release
    /// recorded as `# vX.Y.Z` or the short `# vX.Y` Dependabot writes, and
    /// never a retired release. A reviewed upgrade passes without a test edit;
    /// a revert to v1.12 does not.
    fn check_pin(pin: &str) -> Result<(), String> {
        let (sha, version) = pin
            .rsplit_once(" # ")
            .ok_or_else(|| format!("the pin carries its release comment: {pin}"))?;
        if sha.len() != 40
            || !sha
                .chars()
                .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c))
        {
            return Err(format!(
                "the pin must be a full lowercase commit SHA, not a tag: {sha}"
            ));
        }
        if RETIRED_PINS.contains(&sha) {
            return Err(format!(
                "the Codex step must not return to a retired pin ({})",
                version.trim()
            ));
        }
        let release = version
            .trim()
            .strip_prefix('v')
            .ok_or_else(|| format!("the pin carries its release as `# vX.Y.Z`: {version}"))?;
        let parts: Vec<&str> = release.split('.').collect();
        let numbered = |part: &str| !part.is_empty() && part.chars().all(|c| c.is_ascii_digit());
        if !(2..=3).contains(&parts.len()) || !parts.iter().all(|part| numbered(part)) {
            return Err(format!("the pin carries its release as `# vX.Y.Z`: {version}"));
        }
        Ok(())
    }

    /// The pin guard's decisions, independent of the tree it runs on. Without
    /// these the rule is only ever seen accepting today's pin, so a revert to
    /// the old exact-SHA assertion (or a malformed release) would pass unseen.
    #[test]
    fn the_pin_guard_accepts_reviewed_releases_and_rejects_the_rest() {
        let sha = "306c6a196a99dcc6582530c396a19d2672d5e9ec";
        for pin in [
            format!("{sha} # v1.14"),
            format!("{sha} # v1.14.0"),
            format!("{sha} # v10.2"),
        ] {
            assert_eq!(check_pin(&pin), Ok(()), "{pin} must pass");
        }
        for (pin, reason) in [
            (sha.to_string(), "release comment"),
            (format!("{sha} # 1.14"), "`# vX.Y.Z`"),
            (format!("{sha} # v1..14"), "`# vX.Y.Z`"),
            (format!("{sha} # v1."), "`# vX.Y.Z`"),
            (format!("{sha} # v1.14-beta"), "`# vX.Y.Z`"),
            ("v1.14 # v1.14".to_string(), "full lowercase commit SHA"),
            (
                "306C6A196A99DCC6582530C396A19D2672D5E9EC # v1.14".to_string(),
                "full lowercase commit SHA",
            ),
            (
                "86365089eb2b84e0a8fb0717b304f8bdcb13b20e # v1.12".to_string(),
                "retired pin (v1.12)",
            ),
        ] {
            let error = check_pin(&pin).expect_err(&pin);
            assert!(
                error.contains(reason),
                "{pin} must fail with {reason}, got: {error}"
            );
        }
    }
}
