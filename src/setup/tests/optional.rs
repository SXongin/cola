use std::collections::HashMap;

use super::{
    FakeReadback, all_grants, existing_config, full_app_info, new_config_paths,
    plan_setup_including_optional, value_list, version,
};
use crate::feishu::device_flow::DeviceFlowMode;
use crate::feishu::manifest;
use crate::setup::{Readiness, SetupPlan, optional_missing_notice};

#[tokio::test]
async fn setup_include_optional_requests_only_the_missing_optional_scope() {
    let dir = tempfile::tempdir().unwrap();
    let paths = existing_config(&dir, "cli_optional", "secret");
    let readback = FakeReadback::ready();

    let SetupPlan::Update { options, configured } =
        plan_setup_including_optional(&paths, &readback).await.unwrap()
    else {
        panic!("an explicit optional request must plan an update");
    };
    assert_eq!(configured.app_id, "cli_optional");
    assert_eq!(
        options.mode,
        DeviceFlowMode::Update {
            app_id: "cli_optional".to_string()
        }
    );
    let addons = options.addons.expect("update addons");
    assert_eq!(
        value_list(&addons, &["scopes", "tenant"]),
        vec![manifest::INSTANT_REMINDER_SCOPE]
    );
    assert!(value_list(&addons, &["events", "items", "tenant"]).is_empty());
    assert!(value_list(&addons, &["callbacks", "items"]).is_empty());
}

#[tokio::test]
async fn setup_include_optional_update_also_requests_the_missing_optional_scope() {
    let dir = tempfile::tempdir().unwrap();
    let paths = existing_config(&dir, "cli_optional_update", "secret");
    let mut info = full_app_info();
    info.scopes.retain(|scope| scope != "im:chat:readonly");
    let readback = FakeReadback {
        info: Ok(info),
        versions: HashMap::from([("oav_1".to_string(), Ok(version(1, manifest::EVENTS)))]),
        grants: Ok(all_grants()),
    };

    let SetupPlan::Update { options, .. } = plan_setup_including_optional(&paths, &readback).await.unwrap()
    else {
        panic!("a config missing a required scope must plan an update");
    };
    let addons = options.addons.expect("update addons");
    assert_eq!(
        value_list(&addons, &["scopes", "tenant"]),
        vec!["im:chat:readonly", manifest::INSTANT_REMINDER_SCOPE]
    );
}

#[tokio::test]
async fn setup_include_optional_reports_ready_when_the_optional_scope_is_present() {
    let dir = tempfile::tempdir().unwrap();
    let paths = existing_config(&dir, "cli_optional_present", "secret");
    let mut readback = FakeReadback::ready();
    let mut info = full_app_info();
    info.scopes.push(manifest::INSTANT_REMINDER_SCOPE.to_string());
    readback.info = Ok(info);

    let SetupPlan::Ready {
        readiness,
        optional_missing,
        ..
    } = plan_setup_including_optional(&paths, &readback).await.unwrap()
    else {
        panic!("an app with every optional scope must report ready");
    };
    assert_eq!(readiness, Readiness::Ready);
    assert!(optional_missing.is_empty());
}

#[tokio::test]
async fn setup_include_optional_does_not_update_while_approval_is_pending() {
    let dir = tempfile::tempdir().unwrap();
    let paths = existing_config(&dir, "cli_pending_optional", "secret");
    let mut info = full_app_info();
    info.online_version_id = None;
    info.unaudit_version_id = Some("oav_review".to_string());
    let readback = FakeReadback {
        info: Ok(info),
        versions: HashMap::from([("oav_review".to_string(), Ok(version(3, manifest::EVENTS)))]),
        grants: Ok(all_grants()),
    };

    let SetupPlan::Ready {
        readiness,
        optional_missing,
        ..
    } = plan_setup_including_optional(&paths, &readback).await.unwrap()
    else {
        panic!("a pending app must report readiness, not start an optional update");
    };
    assert!(
        matches!(readiness, Readiness::PendingApproval { .. }),
        "{readiness:?}"
    );
    assert_eq!(optional_missing, vec![manifest::INSTANT_REMINDER_SCOPE]);
}

#[tokio::test]
async fn setup_include_optional_creation_requests_the_optional_scope() {
    let dir = tempfile::tempdir().unwrap();
    let paths = new_config_paths(&dir);
    let readback = FakeReadback::ready();

    let SetupPlan::Create(options) = plan_setup_including_optional(&paths, &readback).await.unwrap() else {
        panic!("a missing config must still plan creation");
    };
    let addons = options.addons.expect("create addons");
    let scopes = value_list(&addons, &["scopes", "tenant"]);
    assert!(
        scopes
            .iter()
            .any(|scope| scope == manifest::INSTANT_REMINDER_SCOPE),
        "{scopes:?}"
    );
}

#[test]
fn optional_missing_notice_names_the_setup_flag_and_console_link() {
    let notice = optional_missing_notice("cli_notice", &[manifest::INSTANT_REMINDER_SCOPE])
        .expect("a missing optional scope produces a notice");
    assert!(notice.contains("cola setup --include-optional"), "{notice}");
    assert!(notice.contains(manifest::INSTANT_REMINDER_SCOPE), "{notice}");
    assert!(
        notice.contains(&manifest::console_app_url("cli_notice")),
        "{notice}"
    );
}
