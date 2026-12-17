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

/// Deep link to the app's permission/console page, where a tenant admin can
/// grant scopes or enable the bot capability. Lark international tenants use
/// `https://open.larksuite.com/app/{app_id}/auth`; the read-back APIs do not
/// carry a tenant brand, so callers link to the Feishu console.
pub(crate) fn console_app_url(app_id: &str) -> String {
    format!("https://open.feishu.cn/app/{app_id}/auth")
}

pub(crate) fn required_scopes() -> impl Iterator<Item = &'static str> {
    SCOPES
        .iter()
        .filter(|scope| !scope.optional)
        .map(|scope| scope.name)
}

pub(crate) fn optional_scopes() -> impl Iterator<Item = &'static str> {
    SCOPES
        .iter()
        .filter(|scope| scope.optional)
        .map(|scope| scope.name)
}

/// Build a minimal `addons` document (`preset=false`) from the exact scopes,
/// events and callbacks given — the full manifest for creation, or only the
/// missing items for an update.
pub(crate) fn addons_for(scopes: &[&str], events: &[&str], callbacks: &[&str]) -> serde_json::Value {
    serde_json::json!({
        "preset": false,
        "scopes": {
            "tenant": scopes,
            "user": Vec::<&str>::new(),
        },
        "events": {
            "items": {
                "tenant": events,
                "user": Vec::<&str>::new(),
            },
        },
        "callbacks": {
            "items": callbacks,
        },
    })
}

/// The minimal `addons` document for a new app: the manifest's required tenant
/// scopes, events and callbacks.
pub(crate) fn addons_json() -> serde_json::Value {
    let scopes: Vec<&str> = required_scopes().collect();
    addons_for(&scopes, EVENTS, CALLBACKS)
}

/// The full manifest `addons` document, including optional scopes, for an
/// explicit `cola setup --include-optional` create or choose run.
pub(crate) fn addons_json_with_optional() -> serde_json::Value {
    let scopes: Vec<&str> = SCOPES.iter().map(|scope| scope.name).collect();
    addons_for(&scopes, EVENTS, CALLBACKS)
}
