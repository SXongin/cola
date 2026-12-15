//! The one manifest of the Feishu app permissions, events and callbacks cola
//! needs. Device Flow setup, `cola doctor` read-back and the docs consume it.

/// Lets cola read back its own app info and version state for doctor checks.
pub(crate) const SELF_MANAGE_SCOPE: &str = "application:application:self_manage";

/// Instant Reminder's conversation pin is opt-in and never fails a check alone.
pub(crate) const INSTANT_REMINDER_SCOPE: &str = "im:datasync.feed_card.time_sensitive:write";

pub(crate) const RECEIVE_MESSAGE_EVENT: &str = "im.message.receive_v1";

pub(crate) const CARD_ACTION_CALLBACK: &str = "card.action.trigger";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ScopeRequirement {
    pub name: &'static str,
    pub optional: bool,
}

pub(crate) const SCOPES: &[ScopeRequirement] = &[
    ScopeRequirement {
        name: "im:message",
        optional: false,
    },
    ScopeRequirement {
        name: "im:message:send_as_bot",
        optional: false,
    },
    ScopeRequirement {
        name: "im:message.p2p_msg:readonly",
        optional: false,
    },
    ScopeRequirement {
        name: "im:message.group_at_msg:readonly",
        optional: false,
    },
    ScopeRequirement {
        name: "im:chat:readonly",
        optional: false,
    },
    ScopeRequirement {
        name: "contact:contact.base:readonly",
        optional: false,
    },
    ScopeRequirement {
        name: "contact:user.base:readonly",
        optional: false,
    },
    ScopeRequirement {
        name: SELF_MANAGE_SCOPE,
        optional: false,
    },
    ScopeRequirement {
        name: INSTANT_REMINDER_SCOPE,
        optional: true,
    },
];

pub(crate) const EVENTS: &[&str] = &[RECEIVE_MESSAGE_EVENT];

pub(crate) const CALLBACKS: &[&str] = &[CARD_ACTION_CALLBACK];

pub(crate) fn required_scopes() -> impl Iterator<Item = &'static str> {
    SCOPES
        .iter()
        .filter(|scope| !scope.optional)
        .map(|scope| scope.name)
}

/// The minimal `addons` document for Device Flow (`preset=false` plus the
/// manifest's required tenant scopes, events and callbacks).
#[allow(dead_code)] // consumed by the Device Flow setup adapter (#1387)
pub(crate) fn addons_json() -> serde_json::Value {
    serde_json::json!({
        "preset": false,
        "scopes": {
            "tenant": required_scopes().collect::<Vec<_>>(),
            "user": Vec::<&str>::new(),
        },
        "events": {
            "items": {
                "tenant": EVENTS,
                "user": Vec::<&str>::new(),
            },
        },
        "callbacks": {
            "items": CALLBACKS,
        },
    })
}
