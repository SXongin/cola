//! In-memory log capture and level assertions.

// ===== Session-scoped log capture (ADR-0048) =====

/// An in-memory [`tracing_subscriber::fmt::MakeWriter`]: every formatted event
/// appends to one shared byte buffer. Cloneable because `make_writer` hands a
/// fresh writer to each event.
#[derive(Clone, Default)]
struct CaptureBuffer(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for CaptureBuffer {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for CaptureBuffer {
    type Writer = CaptureBuffer;

    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

/// The level the fmt layer rendered on a captured line — the token after the
/// timestamp (`INFO`, `DEBUG`, `WARN`, …). Lets a test pin a line's level,
/// which the capture's TRACE-wide filter would otherwise hide.
pub(crate) fn line_level(line: &str) -> &str {
    line.split_whitespace().nth(1).unwrap_or("")
}

/// The first captured line containing `needle` — the line an assertion is
/// about — or a panic dumping every captured line.
pub(crate) fn line_with<'a>(logs: &'a str, needle: &str) -> &'a str {
    logs.lines()
        .find(|line| line.contains(needle))
        .unwrap_or_else(|| panic!("no captured line contains {needle:?}:\n{logs}"))
}

/// Assert that the captured line containing `needle` was rendered at `level`
/// and — unless `level` is INFO itself — that no same-`needle` line leaks at
/// INFO: the ADR-0048 policy keeps whole payload dumps and ack timings off
/// INFO, so a demoted line that is still emitted there is a regression. The
/// line is returned so the caller can additionally assert on its body.
pub(crate) fn assert_line_level<'a>(logs: &'a str, needle: &str, level: &str) -> &'a str {
    let line = line_with(logs, needle);
    assert_eq!(
        line_level(line),
        level,
        "the {needle:?} line must be rendered at {level}: {line}"
    );
    if level != "INFO" {
        assert!(
            !logs
                .lines()
                .any(|other| line_level(other) == "INFO" && other.contains(needle)),
            "the {needle:?} line must never be emitted at INFO:\n{logs}"
        );
    }
    line
}

/// How many captured lines contain `needle` and were rendered at `level` — the
/// count [`assert_line_level`] cannot express (a WARN-once policy is about how
/// many lines there are, and which level each carries).
pub(crate) fn level_count(logs: &str, needle: &str, level: &str) -> usize {
    logs.lines()
        .filter(|line| line_level(line) == level && line.contains(needle))
        .count()
}

/// Run `body` under a captured subscriber and return its output plus every log
/// line it emitted.
///
/// The subscriber writes production's plain-text, ANSI-free shape into an
/// in-memory buffer ([`CaptureBuffer`]) and is installed with
/// `tracing::subscriber::set_default`, i.e. THREAD-LOCAL: the global subscriber
/// is never touched, so tests stay safe under the harness's parallel threads.
/// No level filter is applied (production's `EnvFilter` default is `cola=info`),
/// so a test can also pin a line's level. Run the body on a current-thread
/// runtime (`#[tokio::test]`) — spawned tasks then share the capture thread and
/// their instrumented spans still land in the buffer.
pub(crate) async fn capture_logs<F, T>(body: F) -> (T, String)
where
    F: std::future::Future<Output = T>,
{
    let buffer = CaptureBuffer::default();
    // A second, sink-writing dispatcher, kept alive for the capture's duration.
    // What defeats the callsite interest cache is REGISTRATION, not TLS
    // installation: `Dispatch::new` registers the dispatch in tracing's
    // dispatcher registry and rebuilds every cached `Interest` — `set_default`
    // below registers this capture the same way. With two registered
    // dispatchers a callsite first hit by a parallel test's thread no longer
    // takes the `JustOne` shortcut (which consults that thread's own, empty,
    // default) and caches `always` instead of `never`.
    let _interest_keepalive = tracing::Dispatch::new(
        tracing_subscriber::fmt()
            .with_max_level(tracing::Level::TRACE)
            .with_writer(std::io::sink)
            .finish(),
    );
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_max_level(tracing::Level::TRACE)
        .with_writer(buffer.clone())
        .finish();

    let guard = tracing::subscriber::set_default(subscriber);
    let output = body.await;
    drop(guard);
    let text = String::from_utf8(buffer.0.lock().unwrap().clone()).expect("the fmt layer writes valid UTF-8");
    (output, text)
}

/// Run `body` under log capture and wait until `needle` appears in the captured
/// log, polling cooperatively (no fixed timing sleep). Returns the body output
/// and the captured text; panics with the text if the line never arrives.
pub(crate) async fn capture_logs_until<F, T>(body: F, needle: &str) -> (T, String)
where
    F: std::future::Future<Output = T>,
{
    let buffer = CaptureBuffer::default();
    let _interest_keepalive = tracing::Dispatch::new(
        tracing_subscriber::fmt()
            .with_max_level(tracing::Level::TRACE)
            .with_writer(std::io::sink)
            .finish(),
    );
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_max_level(tracing::Level::TRACE)
        .with_writer(buffer.clone())
        .finish();
    let guard = tracing::subscriber::set_default(subscriber);
    let output = body.await;
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
    let text = loop {
        let text = String::from_utf8(buffer.0.lock().unwrap().clone()).expect("fmt layer writes UTF-8");
        if text.contains(needle) {
            break text;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "captured logs never contained {needle:?}: {text}"
        );
        tokio::task::yield_now().await;
    };
    drop(guard);
    (output, text)
}
