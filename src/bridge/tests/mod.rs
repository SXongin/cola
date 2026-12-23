//! Integration tests, split by feature out of the `test_support` harness
//! (ticket 05). The harness itself (MockBackend / RecordingPlatform /
//! build_app / incoming / seed_session / ...) lives in
//! [`crate::bridge::test_support`].

pub(crate) mod access;
pub(crate) mod autoaccept_default;
pub(crate) mod capabilities;
pub(crate) mod card_handles;
pub(crate) mod card_map;
pub(crate) mod card_pull;
pub(crate) mod child;
pub(crate) mod cleanup;
pub(crate) mod collect;
pub(crate) mod compaction;
pub(crate) mod config_commands;
pub(crate) mod r#continue;
pub(crate) mod control;
pub(crate) mod cursor;
pub(crate) mod delivery_observer;
pub(crate) mod diff_command;
pub(crate) mod dir;
pub(crate) mod drain;
pub(crate) mod external;
pub(crate) mod harness;
pub(crate) mod interrupted;
pub(crate) mod ledger;
pub(crate) mod leftovers;
pub(crate) mod location_forms;
pub(crate) mod logs;
pub(crate) mod lost_contact;
pub(crate) mod message_pins;
pub(crate) mod misc;
pub(crate) mod mode;
pub(crate) mod model_provider;
pub(crate) mod pending;
pub(crate) mod permission;
pub(crate) mod prompt_render;
pub(crate) mod question;
pub(crate) mod reap;
pub(crate) mod reminder;
pub(crate) mod restart_copy;
pub(crate) mod restart_runtime;
pub(crate) mod session_routing;
pub(crate) mod skill;
pub(crate) mod state;
pub(crate) mod subtask;
pub(crate) mod supplement;
pub(crate) mod surfaces;
pub(crate) mod switch;
pub(crate) mod terminal;
pub(crate) mod terminal_controls;
pub(crate) mod topic;
pub(crate) mod turn_diff_delivery;
pub(crate) mod undeliverable;
pub(crate) mod viewer;
pub(crate) mod wake;
pub(crate) mod worktree;
