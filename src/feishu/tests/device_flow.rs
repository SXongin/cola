//! Device Flow adapter tests: fake transport, recorded Go addons fixture and
//! protocol timing.
//!
//! The `device_flow_addons` fixture records the official Go SDK encoding
//! (`json.Marshal` + default `gzip.NewWriter` + `RawURLEncoding`); its
//! high-entropy values keep the payload incompressible so Go emits the stored
//! DEFLATE block our encoder mirrors byte-for-byte.

use std::collections::VecDeque;
use std::sync::Mutex;
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine as _;
use serde_json::Value;
use url::Url;

use crate::feishu::device_flow::{
    DeviceFlow, DeviceFlowError, DeviceFlowOptions, DeviceFlowTransport, FormReply, UserInfo, encode_addons,
};
use crate::feishu::manifest;

#[derive(Debug, Clone, PartialEq, Eq)]
struct RecordedCall {
    url: String,
    form: Vec<(String, String)>,
    at: tokio::time::Instant,
}

struct FakeTransport {
    calls: Mutex<Vec<RecordedCall>>,
    replies: Mutex<VecDeque<Result<FormReply, DeviceFlowError>>>,
}

impl FakeTransport {
    fn new(replies: Vec<Result<FormReply, DeviceFlowError>>) -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
            replies: Mutex::new(VecDeque::from(replies)),
        }
    }

    fn calls(&self) -> Vec<RecordedCall> {
        self.calls.lock().unwrap().clone()
    }
}

#[async_trait]
impl DeviceFlowTransport for FakeTransport {
    async fn post_form(&self, url: &str, form: &[(&str, &str)]) -> Result<FormReply, DeviceFlowError> {
        self.calls.lock().unwrap().push(RecordedCall {
            url: url.to_string(),
            form: form
                .iter()
                .map(|(key, value)| (key.to_string(), value.to_string()))
                .collect(),
            at: tokio::time::Instant::now(),
        });
        self.replies
            .lock()
            .unwrap()
            .pop_front()
            .expect("fake transport received an unexpected request")
    }
}

fn reply(status: u16, body: impl Into<String>) -> Result<FormReply, DeviceFlowError> {
    Ok(FormReply {
        status,
        body: body.into(),
    })
}

fn begin_body(extra: &str) -> String {
    format!(
        r#"{{"device_code":"device-secret","verification_uri_complete":"https://open.feishu.cn/page/launcher?user_code=abc"{extra}}}"#
    )
}

fn test_options() -> DeviceFlowOptions {
    DeviceFlowOptions::create()
        .with_name("cola")
        .with_domains("https://feishu.test", "https://lark.test")
}

fn form_value<'a>(call: &'a RecordedCall, key: &str) -> Option<&'a str> {
    call.form
        .iter()
        .find(|(name, _)| name == key)
        .map(|(_, value)| value.as_str())
}

fn query_value(url: &str, key: &str) -> Option<String> {
    Url::parse(url)
        .unwrap()
        .query_pairs()
        .find(|(name, _)| name == key)
        .map(|(_, value)| value.into_owned())
}

fn success_body(client_id: &str, client_secret: &str, user_info: &str) -> String {
    format!(r#"{{"client_id":"{client_id}","client_secret":"{client_secret}","user_info":{user_info}}}"#)
}

fn assert_error_redacted(error: &DeviceFlowError, forbidden: &[&str]) {
    for rendered in [format!("{error}"), error.to_string(), format!("{error:?}")] {
        for secret in forbidden {
            assert!(
                !rendered.contains(secret),
                "error output leaked {secret}: {rendered}"
            );
        }
    }
}

#[test]
fn addons_encoding_is_byte_identical_to_the_recorded_go_sdk_fixture() {
    let fixture_json = include_str!("../fixtures/device_flow_addons.json");
    let recorded = include_str!("../fixtures/device_flow_addons.b64").trim();
    let addons: Value = serde_json::from_str(fixture_json).unwrap();

    let encoded = encode_addons(&addons).unwrap();

    assert_eq!(encoded, recorded);
    assert!(!encoded.contains(['+', '/', '=']));
}

#[test]
fn addons_fixture_covers_every_increment_family() {
    let addons: Value = serde_json::from_str(include_str!("../fixtures/device_flow_addons.json")).unwrap();
    assert_eq!(addons["preset"], false);
    let paths: &[&[&str]] = &[
        &["scopes", "tenant"],
        &["scopes", "user"],
        &["events", "items", "tenant"],
        &["events", "items", "user"],
        &["callbacks", "items"],
    ];
    for path in paths {
        let value = path.iter().fold(&addons, |value, key| &value[*key]);
        assert!(
            value.as_array().is_some_and(|items| !items.is_empty()),
            "fixture list {path:?} must not be empty"
        );
    }
}

#[test]
fn addons_round_trip_through_base64url_and_gzip() {
    let addons: Value = serde_json::from_str(include_str!("../fixtures/device_flow_addons.json")).unwrap();
    let encoded = encode_addons(&addons).unwrap();
    let compressed = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(encoded)
        .unwrap();
    let mut decoder = flate2::read::GzDecoder::new(compressed.as_slice());
    let mut json = String::new();
    std::io::Read::read_to_string(&mut decoder, &mut json).unwrap();
    assert_eq!(serde_json::from_str::<Value>(&json).unwrap(), addons);
}

#[tokio::test]
async fn begin_sends_the_required_form_and_builds_the_create_url() {
    let transport = FakeTransport::new(vec![reply(200, begin_body(r#","interval":5,"expires_in":3600"#))]);
    let options = DeviceFlowOptions::create()
        .with_name("cola")
        .with_addons(Some(serde_json::json!({"preset": false})))
        .with_domains("https://feishu.test", "https://lark.test");

    let flow = DeviceFlow::begin(&transport, options).await.unwrap();

    let calls = transport.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].url, "https://feishu.test/oauth/v1/app/registration");
    assert_eq!(form_value(&calls[0], "action"), Some("begin"));
    assert_eq!(form_value(&calls[0], "archetype"), Some("PersonalAgent"));
    assert_eq!(form_value(&calls[0], "auth_method"), Some("client_secret"));
    assert_eq!(
        form_value(&calls[0], "request_user_info"),
        Some("open_id tenant_brand")
    );

    let url = flow.verification_url();
    assert!(url.starts_with("https://open.feishu.cn/page/launcher?"));
    assert_eq!(query_value(url, "user_code").as_deref(), Some("abc"));
    assert_eq!(query_value(url, "from").as_deref(), Some("sdk"));
    assert_eq!(query_value(url, "tp").as_deref(), Some("sdk"));
    assert_eq!(query_value(url, "source").as_deref(), Some("cola"));
    assert_eq!(query_value(url, "name").as_deref(), Some("cola"));
    assert_eq!(query_value(url, "createOnly").as_deref(), Some("true"));
    assert_eq!(query_value(url, "clientID"), None);
    let encoded_addons = query_value(url, "addons").expect("addons param");
    assert_eq!(
        encoded_addons,
        encode_addons(&serde_json::json!({"preset": false})).unwrap()
    );
}

#[tokio::test]
async fn create_options_encode_the_manifest_addons() {
    let transport = FakeTransport::new(vec![reply(200, begin_body(r#","interval":5"#))]);
    let flow = DeviceFlow::begin(&transport, test_options()).await.unwrap();

    let encoded = query_value(flow.verification_url(), "addons").unwrap();
    assert_eq!(encoded, encode_addons(&manifest::addons_json()).unwrap());
}

#[tokio::test]
async fn update_mode_uses_client_id_without_create_only() {
    let transport = FakeTransport::new(vec![reply(200, begin_body(r#","interval":5"#))]);
    let options = DeviceFlowOptions::update("cli_existing")
        .with_addons(None)
        .with_domains("https://feishu.test", "https://lark.test");

    let flow = DeviceFlow::begin(&transport, options).await.unwrap();

    let url = flow.verification_url();
    assert_eq!(query_value(url, "clientID").as_deref(), Some("cli_existing"));
    assert_eq!(query_value(url, "createOnly"), None);
    assert_eq!(query_value(url, "addons"), None);
}

#[tokio::test]
async fn choose_mode_omits_create_only_and_client_id() {
    let transport = FakeTransport::new(vec![reply(200, begin_body(r#","interval":5"#))]);
    let options = DeviceFlowOptions::choose()
        .with_addons(Some(manifest::addons_json()))
        .with_domains("https://feishu.test", "https://lark.test");

    let flow = DeviceFlow::begin(&transport, options).await.unwrap();

    let url = flow.verification_url();
    assert_eq!(query_value(url, "createOnly"), None);
    assert_eq!(query_value(url, "clientID"), None);
    assert_eq!(
        query_value(url, "addons").as_deref(),
        Some(encode_addons(&manifest::addons_json()).unwrap().as_str())
    );
}

#[tokio::test]
async fn timing_uses_live_expires_in_over_expire_in() {
    let transport = FakeTransport::new(vec![reply(
        200,
        begin_body(r#","interval":5,"expires_in":3600,"expire_in":60"#),
    )]);
    let flow = DeviceFlow::begin(&transport, test_options()).await.unwrap();
    assert_eq!(flow.expires_in(), Duration::from_secs(3600));
}

#[tokio::test]
async fn timing_falls_back_to_expire_in_when_expires_in_is_absent() {
    let transport = FakeTransport::new(vec![reply(200, begin_body(r#","interval":5,"expire_in":60"#))]);
    let flow = DeviceFlow::begin(&transport, test_options()).await.unwrap();
    assert_eq!(flow.expires_in(), Duration::from_secs(60));
}

#[tokio::test]
async fn timing_defaults_when_the_server_omits_interval_and_expiry() {
    let transport = FakeTransport::new(vec![reply(200, begin_body(""))]);
    let flow = DeviceFlow::begin(&transport, test_options()).await.unwrap();
    assert_eq!(flow.interval(), Duration::from_secs(5));
    assert_eq!(flow.expires_in(), Duration::from_secs(600));
}

#[tokio::test]
async fn timing_honors_a_zero_expiry_instead_of_defaulting() {
    let transport = FakeTransport::new(vec![reply(200, begin_body(r#","interval":5,"expires_in":0"#))]);
    let flow = DeviceFlow::begin(&transport, test_options()).await.unwrap();
    assert_eq!(flow.expires_in(), Duration::ZERO);
}

#[tokio::test]
async fn huge_expiry_is_handled_without_panicking() {
    let transport = FakeTransport::new(vec![reply(
        200,
        begin_body(r#","interval":5,"expires_in":9223372036854775807"#),
    )]);
    match DeviceFlow::begin(&transport, test_options()).await {
        Ok(flow) => assert_eq!(flow.expires_in(), Duration::from_secs(i64::MAX as u64)),
        Err(error) => assert!(matches!(error, DeviceFlowError::InvalidResponse(_)), "{error:?}"),
    }
}

#[tokio::test]
async fn zero_expiry_expires_before_polling() {
    let transport = FakeTransport::new(vec![reply(200, begin_body(r#","interval":5,"expires_in":0"#))]);
    let mut flow = DeviceFlow::begin(&transport, test_options()).await.unwrap();
    let error = flow.wait(&transport).await.unwrap_err();
    assert!(matches!(error, DeviceFlowError::ExpiredToken { .. }), "{error:?}");
    assert_eq!(transport.calls().len(), 1, "only the begin request may be sent");
}

#[tokio::test(start_paused = true)]
async fn authorization_pending_on_http_400_then_success_and_first_poll_is_immediate() {
    let transport = FakeTransport::new(vec![
        reply(200, begin_body(r#","interval":5,"expires_in":3600"#)),
        reply(
            400,
            r#"{"error":"authorization_pending","error_description":"","code":20094}"#,
        ),
        reply(
            200,
            success_body(
                "cli_new",
                "sec_new",
                r#"{"open_id":"ou_1","tenant_brand":"feishu"}"#,
            ),
        ),
    ]);
    let mut flow = DeviceFlow::begin(&transport, test_options()).await.unwrap();

    let result = flow.wait(&transport).await.unwrap();

    assert_eq!(result.client_id, "cli_new");
    assert_eq!(result.client_secret, "sec_new");
    assert_eq!(
        result.user_info,
        Some(UserInfo {
            open_id: Some("ou_1".to_string()),
            tenant_brand: Some("feishu".to_string()),
        })
    );
    let calls = transport.calls();
    assert_eq!(calls.len(), 3);
    assert_eq!(calls[1].url, "https://feishu.test/oauth/v1/app/registration");
    assert_eq!(form_value(&calls[1], "action"), Some("poll"));
    assert_eq!(form_value(&calls[1], "device_code"), Some("device-secret"));
    assert_eq!(calls[1].at, calls[0].at, "the first poll must be immediate");
    assert_eq!(calls[2].at - calls[1].at, Duration::from_secs(5));
}

#[tokio::test(start_paused = true)]
async fn slow_down_increases_the_interval_by_five_seconds() {
    let transport = FakeTransport::new(vec![
        reply(200, begin_body(r#","interval":5,"expires_in":3600"#)),
        reply(400, r#"{"error":"authorization_pending"}"#),
        reply(
            400,
            r#"{"error":"slow_down","error_description":"too frequent","code":20095}"#,
        ),
        reply(200, success_body("cli_new", "sec_new", "null")),
    ]);
    let mut flow = DeviceFlow::begin(&transport, test_options()).await.unwrap();

    flow.wait(&transport).await.unwrap();

    let calls = transport.calls();
    assert_eq!(calls.len(), 4);
    assert_eq!(calls[2].at - calls[1].at, Duration::from_secs(5));
    assert_eq!(calls[3].at - calls[2].at, Duration::from_secs(10));
    assert_eq!(flow.interval(), Duration::from_secs(10));
}

#[tokio::test]
async fn access_denied_is_a_terminal_typed_error() {
    let transport = FakeTransport::new(vec![
        reply(200, begin_body(r#","interval":1"#)),
        reply(400, r#"{"error":"access_denied","error_description":"denied"}"#),
    ]);
    let mut flow = DeviceFlow::begin(&transport, test_options()).await.unwrap();

    let error = flow.wait(&transport).await.unwrap_err();

    assert_eq!(
        error,
        DeviceFlowError::AccessDenied {
            description: "denied".to_string()
        }
    );
    assert_eq!(transport.calls().len(), 2);
}

#[tokio::test]
async fn expired_token_is_a_terminal_typed_error() {
    let transport = FakeTransport::new(vec![
        reply(200, begin_body(r#","interval":1"#)),
        reply(
            400,
            r#"{"error":"expired_token","error_description":"code expired"}"#,
        ),
    ]);
    let mut flow = DeviceFlow::begin(&transport, test_options()).await.unwrap();

    let error = flow.wait(&transport).await.unwrap_err();

    assert_eq!(
        error,
        DeviceFlowError::ExpiredToken {
            description: "code expired".to_string()
        }
    );
    assert_eq!(transport.calls().len(), 2);
}

#[tokio::test]
async fn unknown_server_errors_are_typed() {
    let transport = FakeTransport::new(vec![
        reply(200, begin_body(r#","interval":1"#)),
        reply(
            400,
            r#"{"error":"invalid_response","error_description":"unexpected"}"#,
        ),
    ]);
    let mut flow = DeviceFlow::begin(&transport, test_options()).await.unwrap();

    let error = flow.wait(&transport).await.unwrap_err();

    assert_eq!(
        error,
        DeviceFlowError::Unknown {
            code: "invalid_response".to_string(),
            description: "unexpected".to_string(),
        }
    );
}

#[tokio::test(start_paused = true)]
async fn a_response_with_neither_error_nor_both_credentials_keeps_polling() {
    let transport = FakeTransport::new(vec![
        reply(200, begin_body(r#","interval":5,"expires_in":3600"#)),
        reply(200, "{}"),
        reply(200, r#"{"client_id":"cli_only","client_secret":""}"#),
        reply(200, success_body("cli_new", "sec_new", "null")),
    ]);
    let mut flow = DeviceFlow::begin(&transport, test_options()).await.unwrap();

    let result = flow.wait(&transport).await.unwrap();

    assert_eq!(result.client_id, "cli_new");
    assert_eq!(result.client_secret, "sec_new");
    let calls = transport.calls();
    assert_eq!(calls.len(), 4);
    assert_eq!(form_value(&calls[2], "action"), Some("poll"));
    assert_eq!(form_value(&calls[3], "action"), Some("poll"));
}

#[tokio::test(start_paused = true)]
async fn lark_brand_switches_domain_once_and_polls_immediately_again() {
    let transport = FakeTransport::new(vec![
        reply(200, begin_body(r#","interval":5,"expires_in":3600"#)),
        reply(
            400,
            r#"{"error":"authorization_pending","user_info":{"open_id":"ou_lark","tenant_brand":"lark"}}"#,
        ),
        reply(
            400,
            r#"{"error":"authorization_pending","user_info":{"open_id":"ou_lark","tenant_brand":"lark"}}"#,
        ),
        reply(
            200,
            success_body(
                "cli_lark",
                "sec_lark",
                r#"{"open_id":"ou_lark","tenant_brand":"lark"}"#,
            ),
        ),
    ]);
    let mut flow = DeviceFlow::begin(&transport, test_options()).await.unwrap();

    let result = flow.wait(&transport).await.unwrap();

    assert_eq!(
        result.user_info,
        Some(UserInfo {
            open_id: Some("ou_lark".to_string()),
            tenant_brand: Some("lark".to_string()),
        })
    );
    let calls = transport.calls();
    assert_eq!(calls.len(), 4);
    assert!(calls[1].url.starts_with("https://feishu.test/"));
    assert!(calls[2].url.starts_with("https://lark.test/"));
    assert!(calls[3].url.starts_with("https://lark.test/"));
    assert_eq!(calls[2].at, calls[1].at, "the Lark re-poll must be immediate");
    assert_eq!(calls[3].at - calls[2].at, Duration::from_secs(5));
}

#[tokio::test(start_paused = true)]
async fn polling_is_bounded_by_the_server_expiry() {
    let transport = FakeTransport::new(vec![
        reply(200, begin_body(r#","interval":5,"expires_in":12"#)),
        reply(400, r#"{"error":"authorization_pending"}"#),
        reply(400, r#"{"error":"authorization_pending"}"#),
        reply(400, r#"{"error":"authorization_pending"}"#),
    ]);
    let mut flow = DeviceFlow::begin(&transport, test_options()).await.unwrap();

    let error = flow.wait(&transport).await.unwrap_err();

    assert!(matches!(error, DeviceFlowError::ExpiredToken { .. }));
    assert_eq!(transport.calls().len(), 4);
}

#[tokio::test(start_paused = true)]
async fn expiry_deadline_starts_at_begin_not_at_wait() {
    let transport = FakeTransport::new(vec![
        reply(200, begin_body(r#","interval":5,"expires_in":12"#)),
        reply(400, r#"{"error":"authorization_pending"}"#),
        reply(400, r#"{"error":"authorization_pending"}"#),
    ]);
    let mut flow = DeviceFlow::begin(&transport, test_options()).await.unwrap();
    tokio::time::advance(Duration::from_secs(3)).await;

    let error = flow.wait(&transport).await.unwrap_err();

    assert!(matches!(error, DeviceFlowError::ExpiredToken { .. }));
    let calls = transport.calls();
    assert_eq!(
        calls.len(),
        3,
        "begin + polls at 3s and 8s; the 12s expiry from begin stops a 13s poll"
    );
    assert_eq!(calls[2].at - calls[0].at, Duration::from_secs(8));
}

#[tokio::test]
async fn debug_output_redacts_device_code_and_client_secret() {
    let transport = FakeTransport::new(vec![
        reply(200, begin_body(r#","interval":5"#)),
        reply(200, success_body("cli_new", "super-secret", "null")),
    ]);
    let mut flow = DeviceFlow::begin(&transport, test_options()).await.unwrap();
    let flow_debug = format!("{flow:?}");
    assert!(!flow_debug.contains("device-secret"), "{flow_debug}");
    assert!(flow_debug.contains("<redacted>"));

    let credentials = flow.wait(&transport).await.unwrap();
    let credentials_debug = format!("{credentials:?}");
    assert!(!credentials_debug.contains("super-secret"), "{credentials_debug}");
    assert!(credentials_debug.contains("<redacted>"));
}

#[tokio::test]
async fn poll_error_display_redacts_echoed_device_code_and_client_secret() {
    let transport = FakeTransport::new(vec![
        reply(200, begin_body(r#","interval":1"#)),
        reply(
            400,
            r#"{"error":"access_denied","error_description":"denied device-secret and secret-echo","client_secret":"secret-echo"}"#,
        ),
    ]);
    let mut flow = DeviceFlow::begin(&transport, test_options()).await.unwrap();

    let error = flow.wait(&transport).await.unwrap_err();

    assert!(matches!(error, DeviceFlowError::AccessDenied { .. }));
    assert_error_redacted(&error, &["device-secret", "secret-echo"]);
    assert!(error.to_string().contains("<redacted>"));
}

#[tokio::test]
async fn unknown_poll_error_redacts_echoed_code_and_description() {
    let transport = FakeTransport::new(vec![
        reply(200, begin_body(r#","interval":1"#)),
        reply(
            400,
            r#"{"error":"weird-device-secret","error_description":"unexpected secret-echo","client_secret":"secret-echo"}"#,
        ),
    ]);
    let mut flow = DeviceFlow::begin(&transport, test_options()).await.unwrap();

    let error = flow.wait(&transport).await.unwrap_err();

    assert!(matches!(error, DeviceFlowError::Unknown { .. }));
    assert_error_redacted(&error, &["device-secret", "secret-echo"]);
}

#[tokio::test]
async fn begin_error_display_redacts_echoed_device_code_and_client_secret() {
    let transport = FakeTransport::new(vec![reply(
        400,
        r#"{"error":"invalid_request","error_description":"bad device-secret and secret-begin","device_code":"device-secret","client_secret":"secret-begin"}"#,
    )]);

    let error = DeviceFlow::begin(&transport, test_options()).await.unwrap_err();

    assert!(matches!(error, DeviceFlowError::Unknown { .. }));
    assert_error_redacted(&error, &["device-secret", "secret-begin"]);
    assert!(error.to_string().contains("<redacted>"));
}

#[tokio::test(start_paused = true)]
async fn poll_transport_error_display_redacts_known_flow_secrets() {
    let transport = FakeTransport::new(vec![
        reply(200, begin_body(r#","interval":5,"expires_in":3600"#)),
        reply(
            400,
            r#"{"error":"authorization_pending","client_secret":"secret-tracked"}"#,
        ),
        Err(DeviceFlowError::Transport(
            "poll failed for device-secret and secret-tracked".to_string(),
        )),
    ]);
    let mut flow = DeviceFlow::begin(&transport, test_options()).await.unwrap();

    let error = flow.wait(&transport).await.unwrap_err();

    assert!(matches!(error, DeviceFlowError::Transport(_)));
    assert_error_redacted(&error, &["device-secret", "secret-tracked"]);
    assert!(error.to_string().contains("<redacted>"));
}

#[tokio::test]
async fn invalid_json_and_missing_begin_fields_are_typed_errors() {
    let transport = FakeTransport::new(vec![reply(400, "not json")]);
    let error = DeviceFlow::begin(&transport, test_options()).await.unwrap_err();
    assert!(matches!(error, DeviceFlowError::InvalidResponse(_)));

    let transport = FakeTransport::new(vec![reply(200, r#"{"verification_uri_complete":"https://x"}"#)]);
    let error = DeviceFlow::begin(&transport, test_options()).await.unwrap_err();
    assert_eq!(
        error,
        DeviceFlowError::InvalidResponse("device_code is empty".to_string())
    );
}
