//! Neutral **Session Config Option** DTOs (ADR-0147, ticket #1597).
//!
//! One agent-declared select, grouped-select or boolean setting for a Session,
//! its current value and its ordered choices/groups. The adapter-neutral read
//! and write seams live on `Backend` (`session_config_options` /
//! `set_session_config_option`).

/// One neutral **Session Config Option**: an agent-declared select,
/// grouped-select or boolean setting for a Session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionConfigOption {
    pub id: String,
    pub name: String,
    pub description: Option<String>,
    /// The option's semantic category (`model`, `mode`, …), `None` when the
    /// agent gave none.
    pub category: Option<String>,
    pub kind: SessionConfigOptionKind,
    pub current_value: SessionConfigOptionValue,
    /// Flat choices for [`SessionConfigOptionKind::Select`].
    pub options: Vec<SessionConfigOptionChoice>,
    /// Grouped choices for [`SessionConfigOptionKind::GroupedSelect`].
    pub groups: Vec<SessionConfigOptionGroup>,
}

impl SessionConfigOption {
    /// Every selectable choice in agent order, flattening grouped choices.
    pub fn choices(&self) -> Vec<&SessionConfigOptionChoice> {
        if self.kind == SessionConfigOptionKind::GroupedSelect {
            self.groups
                .iter()
                .flat_map(|group| group.options.iter())
                .collect()
        } else {
            self.options.iter().collect()
        }
    }

    /// The choice matching `value`, if any.
    pub fn choice(&self, value: &str) -> Option<&SessionConfigOptionChoice> {
        self.choices().into_iter().find(|choice| choice.value == value)
    }

    /// Whether this option is the model picker (`/model`).
    pub fn is_model(&self) -> bool {
        self.category
            .as_deref()
            .is_some_and(|category| category.eq_ignore_ascii_case("model"))
    }

    /// Whether this option is the Session mode picker (`/mode`). ACP's
    /// `category: "mode"` selects how the session behaves (for example its
    /// approval policy or plan/build mode); it is not an Agent selector.
    pub fn is_mode(&self) -> bool {
        self.category
            .as_deref()
            .is_some_and(|category| category.eq_ignore_ascii_case("mode"))
    }

    /// Whether this option is the reasoning/thought level picker (`/think`).
    pub fn is_thought_level(&self) -> bool {
        self.category
            .as_deref()
            .is_some_and(|category| category.eq_ignore_ascii_case("thought_level"))
    }

    /// Whether this option belongs to generic `/settings` rather than the
    /// dedicated `/model`, `/mode` or `/think` pickers.
    pub fn belongs_to_settings(&self) -> bool {
        !self.is_model() && !self.is_mode() && !self.is_thought_level()
    }
}

/// The stated type of one Session Config Option.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionConfigOptionKind {
    Select,
    GroupedSelect,
    Boolean,
}

/// The current value of one Session Config Option.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionConfigOptionValue {
    Select(String),
    Bool(bool),
}

impl SessionConfigOptionValue {
    pub fn as_select(&self) -> Option<&str> {
        match self {
            Self::Select(value) => Some(value),
            Self::Bool(_) => None,
        }
    }
}

/// One selectable choice of a select Session Config Option.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionConfigOptionChoice {
    pub value: String,
    pub name: String,
    pub description: Option<String>,
}

/// One titled group of choices inside a grouped-select Session Config Option.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionConfigOptionGroup {
    pub group: String,
    pub name: String,
    pub description: Option<String>,
    pub options: Vec<SessionConfigOptionChoice>,
}
