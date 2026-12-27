use crate::setup::{TerminalSize, render_terminal_qr, verification_display, wrapped_rows};

fn terminal(columns: usize, rows: usize) -> Option<TerminalSize> {
    Some(TerminalSize { columns, rows })
}

#[test]
fn wrapped_rows_counts_wide_characters_as_two_columns() {
    assert_eq!(wrapped_rows("中文", 4), 1);
    assert_eq!(wrapped_rows("中文", 3), 2);
}

#[test]
fn terminal_qr_renders_a_block_image_for_a_verification_url() {
    let url = "https://open.feishu.cn/page/launcher?user_code=abc&addons=xyz";
    let qr = render_terminal_qr(url).unwrap();
    assert!(qr.lines().count() > 4, "a QR block spans many rows: {qr}");
    assert!(
        qr.contains(['█', '▀', '▄']),
        "the terminal renderer draws block pixels: {qr}"
    );
}

#[test]
fn terminal_qr_stays_within_80_columns_for_a_long_verification_url() {
    let url = format!("https://open.feishu.cn/page/launcher?addons={}", "a".repeat(340));
    let qr = render_terminal_qr(&url).unwrap();
    let columns = qr.lines().map(|line| line.chars().count()).max().unwrap();
    assert!(
        columns <= 80,
        "low error correction keeps the symbol within an 80-column terminal: {columns}"
    );
}

#[test]
fn verification_display_shows_the_qr_only_on_an_interactive_terminal() {
    let url = "https://open.feishu.cn/page/launcher?user_code=abc";

    let interactive = verification_display(url, true, terminal(200, 100));
    assert!(interactive.contains(url), "{interactive}");
    assert!(
        interactive.contains(['█', '▀', '▄']),
        "a TTY display draws the QR block: {interactive}"
    );

    let piped = verification_display(url, false, terminal(200, 100));
    assert!(piped.contains(url), "{piped}");
    assert!(
        !piped.contains(['█', '▀', '▄']),
        "a non-TTY display must not draw a QR block: {piped}"
    );
}

#[test]
fn verification_display_skips_the_qr_on_a_narrow_terminal() {
    let url = "https://open.feishu.cn/page/launcher?user_code=abc";
    let display = verification_display(url, true, terminal(20, 100));
    assert!(display.contains(url), "the link remains: {display}");
    assert!(
        display.contains("当前终端 20×100 放不下完整二维码"),
        "the narrow terminal gets a size warning: {display}"
    );
    assert!(
        !display.contains(['█', '▀', '▄']),
        "a narrow terminal must fall back to the link only: {display}"
    );
}

#[test]
fn verification_display_skips_the_qr_on_a_short_terminal() {
    let url = "https://open.feishu.cn/page/launcher?user_code=abc";
    let display = verification_display(url, true, terminal(200, 10));
    assert!(display.contains(url), "the link remains: {display}");
    assert!(
        display.contains("当前终端 200×10 放不下完整二维码"),
        "the short terminal gets a size warning: {display}"
    );
    assert!(
        !display.contains(['█', '▀', '▄']),
        "a short terminal must fall back to the link only: {display}"
    );
}

#[test]
fn verification_display_allows_the_qr_at_its_exact_column_width() {
    let url = format!("https://open.feishu.cn/page/launcher?addons={}", "a".repeat(340));
    let qr = render_terminal_qr(&url).unwrap();
    let columns = qr.lines().map(|line| line.chars().count()).max().unwrap();

    let exact = verification_display(&url, true, terminal(columns, 60));
    assert!(
        exact.contains(['█', '▀', '▄']),
        "the exact column count fits the QR without wrapping: {exact}"
    );

    let narrow = verification_display(&url, true, terminal(columns - 1, 60));
    assert!(
        narrow.contains("放不下完整二维码"),
        "one column fewer must fall back to the link: {narrow}"
    );
    assert!(
        !narrow.contains(['█', '▀', '▄']),
        "the narrow display must not draw a wrapping QR: {narrow}"
    );
}

#[test]
fn verification_display_falls_back_when_the_wrapped_link_leaves_no_spare_row() {
    let url = format!("https://open.feishu.cn/page/launcher?addons={}", "a".repeat(340));
    let exact = verification_display(&url, true, terminal(80, 46));
    assert!(exact.contains("当前终端 80×46 放不下完整二维码"), "{exact}");
    assert!(
        !exact.contains(['█', '▀', '▄']),
        "a block touching the bottom row must not risk scrolling its top off: {exact}"
    );

    let roomy = verification_display(&url, true, terminal(80, 47));
    assert!(
        roomy.contains(['█', '▀', '▄']),
        "one spare row keeps the wrapped link and QR visible: {roomy}"
    );
}

#[test]
fn verification_display_falls_back_to_the_link_when_terminal_size_is_unknown() {
    let url = "https://open.feishu.cn/page/launcher?user_code=abc";
    let display = verification_display(url, true, None);
    assert!(display.contains(url), "the link remains: {display}");
    assert!(
        display.contains("无法获取终端尺寸"),
        "an unknown size gets a clear fallback message: {display}"
    );
    assert!(
        !display.contains(['█', '▀', '▄']),
        "unknown size must not risk drawing a broken QR: {display}"
    );
}

#[test]
fn an_unrenderable_verification_url_still_prints_the_link() {
    let url = format!("https://open.feishu.cn/page/launcher?addons={}", "a".repeat(4000));
    let display = verification_display(&url, true, terminal(200, 100));
    assert!(display.contains(&url), "the link remains: {display}");
    assert!(
        display.contains("无法生成二维码"),
        "the QR failure is a warning, not a setup failure: {display}"
    );
}
