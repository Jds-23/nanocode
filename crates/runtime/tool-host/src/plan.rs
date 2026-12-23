use std::{collections::BTreeMap, sync::Arc};

use nanocode_sync::Atom;
use nanocode_tools::{ToolInput, ToolOutput};
use nanocode_types_core::turn_types::{EffectClass, Effects};
use serde_json::Value;

const CELL_TOOLS: [&str; 2] = ["exec", "wait"];
const SHELL_TOOLS: [(&str, &str); 2] = [("Bash", "command"), ("exec_command", "cmd")];
const POLLING_TOOL: &str = "write_stdin";
const POLLING_INPUT: &str = "chars";
const PLAN_FILE_WRITERS: [&str; 2] = ["Edit", "Write"];
const PLAN_FILE_INPUT: &str = "file_path";

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct PlanScope {
    plan_file: Option<Arc<str>>,
}

impl PlanScope {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn with_plan_file(plan_file: impl Into<Arc<str>>) -> Self {
        let plan_file = plan_file.into();
        assert!(!plan_file.is_empty(), "a plan file has a path");
        Self {
            plan_file: Some(plan_file),
        }
    }

    #[must_use]
    pub fn plan_file(&self) -> Option<&str> {
        self.plan_file.as_deref()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PlanCall {
    Direct,
    Nested,
}

pub struct PlanGate {
    sessions: Atom<BTreeMap<Arc<str>, PlanScope>>,
    effects: Effects,
}

impl Default for PlanGate {
    fn default() -> Self {
        Self {
            sessions: Atom::default(),
            effects: Effects::builtin(),
        }
    }
}

impl std::fmt::Debug for PlanGate {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let sessions = self.sessions.read(BTreeMap::len);
        formatter
            .debug_struct("PlanGate")
            .field("sessions", &sessions)
            .finish()
    }
}

impl PlanGate {
    pub fn enter(&self, session_id: &str, scope: PlanScope) {
        assert!(!session_id.is_empty(), "plan mode belongs to a session");
        self.sessions.update(|sessions| {
            sessions.insert(Arc::from(session_id), scope.clone());
        });
        assert!(self.planning(session_id), "the session entered plan mode");
    }

    pub fn leave(&self, session_id: &str) -> Option<PlanScope> {
        assert!(!session_id.is_empty(), "plan mode belongs to a session");
        let left = self.sessions.update(|sessions| sessions.remove(session_id));
        assert!(!self.planning(session_id), "the session left plan mode");
        left
    }

    #[must_use]
    pub fn scope(&self, session_id: &str) -> Option<PlanScope> {
        self.sessions
            .read(|sessions| sessions.get(session_id).cloned())
    }

    #[must_use]
    pub fn planning(&self, session_id: &str) -> bool {
        self.sessions
            .read(|sessions| sessions.contains_key(session_id))
    }

    #[must_use]
    pub fn admits(&self, session_id: &str, tool: &str, input: &Value, call: PlanCall) -> bool {
        let Some(scope) = self.scope(session_id) else {
            return true;
        };
        if call == PlanCall::Nested && crate::sim::mutated(crate::sim::Mutation::PlanNestedOpen) {
            return true;
        }
        self.read_only(&scope, tool, input, call)
    }

    pub(crate) fn refusal(
        &self,
        session_id: &str,
        tool: &str,
        input: &ToolInput,
    ) -> Option<ToolOutput> {
        if !self.planning(session_id) {
            return None;
        }
        let input = match input {
            ToolInput::Function(_) | ToolInput::SharedFunction(_) => input
                .function_str()
                .ok()
                .and_then(|text| serde_json::from_str::<Value>(text).ok())
                .unwrap_or(Value::Null),
            ToolInput::Freeform(_) => Value::Null,
        };
        self.refused(session_id, tool, &input, PlanCall::Direct)
    }

    pub(crate) fn refused(
        &self,
        session_id: &str,
        tool: &str,
        input: &Value,
        call: PlanCall,
    ) -> Option<ToolOutput> {
        if self.admits(session_id, tool, input, call) {
            return None;
        }
        let scope = self.scope(session_id)?;
        Some(ToolOutput::error(refusal_text(tool, &scope)))
    }

    pub(crate) fn refuses_cells(&self, session_id: &str) -> Option<String> {
        self.planning(session_id)
            .then(|| CELLS_UNCHECKED.to_owned())
    }

    fn read_only(&self, scope: &PlanScope, tool: &str, input: &Value, call: PlanCall) -> bool {
        if call == PlanCall::Direct && CELL_TOOLS.contains(&tool) {
            return true;
        }
        if self.effects.of(tool) == EffectClass::None {
            return true;
        }
        if let Some((_, field)) = SHELL_TOOLS.iter().find(|(name, _)| *name == tool) {
            return input
                .get(field)
                .and_then(Value::as_str)
                .is_some_and(|script| psh_classify::classify(script).read_only());
        }
        if tool == POLLING_TOOL {
            return input
                .get(POLLING_INPUT)
                .is_none_or(|chars| chars.as_str() == Some(""));
        }
        PLAN_FILE_WRITERS.contains(&tool)
            && scope.plan_file().is_some_and(|plan_file| {
                input.get(PLAN_FILE_INPUT).and_then(Value::as_str) == Some(plan_file)
            })
    }
}

const CELLS_UNCHECKED: &str = "Plan mode is on, and this exec cell would run where its nested tool calls cannot be checked, so it was not started. Use read-only tools directly until the user approves a plan.";

fn refusal_text(tool: &str, scope: &PlanScope) -> String {
    let allowed = match scope.plan_file() {
        Some(plan_file) => format!(
            "Only read-only tools and commands run until the user approves a plan, and the one file you may write is the plan file {plan_file}."
        ),
        None => "Only read-only tools and commands run until the user approves a plan.".to_owned(),
    };
    format!("Plan mode is on, so this call to `{tool}` was not run. {allowed}")
}
