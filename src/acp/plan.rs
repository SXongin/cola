//! ACP plan updates mapped onto the neutral [`TodoList`] (ADR-0106, ADR-0147
//! decision 6): the classic whole-list `plan` and the identified
//! `plan_update`/`plan_removed` operations the `plan` client capability covers.

use serde_json::Value;

use crate::backend::{TodoList, TodoStatus, TodoStep};

/// The plans currently known to one Session. Each update replaces the whole
/// plan it names; the display surface shows the most recently updated plan.
#[derive(Debug, Default)]
pub(crate) struct PlanBook {
    plans: Vec<NamedPlan>,
    /// The plan id currently shown on the surface; `None` is no visible plan.
    visible: Option<Option<String>>,
}

#[derive(Debug)]
struct NamedPlan {
    id: Option<String>,
    todo: TodoList,
}

impl PlanBook {
    /// Replace the classic unnamed plan with `update.entries`.
    pub(crate) fn apply_plan(&mut self, update: &Value) -> bool {
        let Some(entries) = update.get("entries").and_then(Value::as_array) else {
            return false;
        };
        let todo = decode_entries(entries);
        self.replace(None, todo);
        true
    }

    /// Replace the identified plan named by `update.plan`, whether items or
    /// Markdown.
    pub(crate) fn apply_plan_update(&mut self, update: &Value) -> bool {
        let Some(plan) = update.get("plan").and_then(Value::as_object) else {
            return false;
        };
        let Some(id) = plan.get("planId").and_then(Value::as_str) else {
            return false;
        };
        let todo = match plan.get("type").and_then(Value::as_str) {
            Some("items") => plan
                .get("entries")
                .and_then(Value::as_array)
                .map(|entries| decode_entries(entries))
                .unwrap_or_default(),
            Some("markdown") => plan
                .get("content")
                .and_then(Value::as_str)
                .map(markdown_plan)
                .unwrap_or_default(),
            _ => return false,
        };
        self.replace(Some(id.to_string()), todo);
        true
    }

    /// Remove an identified plan. An unknown id is ignored (ACP requires that);
    /// removing the visible plan clears the surface instead of falling back to
    /// an older plan.
    pub(crate) fn remove(&mut self, update: &Value) -> bool {
        let Some(id) = update.get("planId").and_then(Value::as_str) else {
            return false;
        };
        let Some(index) = self.plans.iter().position(|plan| plan.id.as_deref() == Some(id)) else {
            return false;
        };
        self.plans.remove(index);
        if self
            .visible
            .as_ref()
            .is_some_and(|key| key.as_deref() == Some(id))
        {
            self.visible = None;
        }
        true
    }

    /// The whole checklist the card-tail plan surface should render now.
    pub(crate) fn visible(&self) -> Option<TodoList> {
        let key = self.visible.as_ref()?;
        self.plans
            .iter()
            .find(|plan| &plan.id == key)
            .map(|plan| plan.todo.clone())
    }

    fn replace(&mut self, id: Option<String>, todo: TodoList) {
        if let Some(index) = self.plans.iter().position(|plan| plan.id == id) {
            self.plans.remove(index);
        }
        self.plans.push(NamedPlan { id: id.clone(), todo });
        self.visible = Some(id);
    }
}

fn decode_entries(entries: &[Value]) -> TodoList {
    let steps = entries
        .iter()
        .filter_map(|entry| {
            let text = entry.get("content").and_then(Value::as_str)?;
            if text.is_empty() {
                return None;
            }
            let status = match entry.get("status").and_then(Value::as_str).unwrap_or("pending") {
                "pending" => TodoStatus::Pending,
                "in_progress" => TodoStatus::InProgress,
                "completed" => TodoStatus::Completed,
                other => TodoStatus::Other(other.to_string()),
            };
            Some(TodoStep {
                text: text.to_string(),
                status,
            })
        })
        .collect();
    TodoList {
        explanation: None,
        steps,
    }
}

/// A Markdown plan has no structured steps on the wire; checklist lines
/// (`- [ ]` / `- [x]`) become their matching steps, non-checklist prose rides
/// as the list explanation beside them, and a prose-only plan stays visible as
/// one pending step instead of being silently dropped.
fn markdown_plan(content: &str) -> TodoList {
    let mut steps = Vec::new();
    let mut prose = Vec::new();
    for line in content.lines() {
        let trimmed = line.trim_start();
        let (status, text) = if let Some(text) = trimmed
            .strip_prefix("- [ ] ")
            .or_else(|| trimmed.strip_prefix("* [ ] "))
        {
            (TodoStatus::Pending, text)
        } else if let Some(text) = trimmed
            .strip_prefix("- [x] ")
            .or_else(|| trimmed.strip_prefix("- [X] "))
            .or_else(|| trimmed.strip_prefix("* [x] "))
            .or_else(|| trimmed.strip_prefix("* [X] "))
        {
            (TodoStatus::Completed, text)
        } else {
            let line = line.trim_end();
            if !line.trim().is_empty() {
                prose.push(line.trim().to_string());
            }
            continue;
        };
        if !text.trim().is_empty() {
            steps.push(TodoStep {
                text: text.trim().to_string(),
                status,
            });
        }
    }
    if steps.is_empty() {
        let text = content.trim();
        if !text.is_empty() {
            steps.push(TodoStep {
                text: text.to_string(),
                status: TodoStatus::Pending,
            });
        }
        return TodoList {
            explanation: None,
            steps,
        };
    }
    TodoList {
        explanation: (!prose.is_empty()).then(|| prose.join("\n")),
        steps,
    }
}
