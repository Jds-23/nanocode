use std::sync::Arc;

use crate::client::{
    Model,
    collaboration_modes::{CLOSE_TAG, DEFAULT, DEFAULT_SOL, DEFAULT_SOL_62, OPEN_TAG, PLAN},
    responses::{ContentItem, MessageRole, ResponseItem},
};
use nanocode_agent_core::PlanMode;
use nanocode_tool_host::plan::{PlanGate, PlanScope};

const PLAN_HEADING: &str = "# Plan Mode";

pub(crate) struct CodexPlan {
    gate: Arc<PlanGate>,
    session_id: Arc<str>,
    model: Model,
}

impl CodexPlan {
    pub(crate) fn new(gate: Arc<PlanGate>, session_id: &str, model: Model) -> Arc<Self> {
        assert!(!session_id.is_empty(), "plan mode belongs to a session");
        assert!(
            PLAN.starts_with(PLAN_HEADING),
            "the pinned Plan template names itself"
        );
        Arc::new(Self {
            gate,
            session_id: Arc::from(session_id),
            model,
        })
    }

    pub(crate) fn mode(&self) -> PlanMode {
        if self.gate.planning(&self.session_id) {
            PlanMode::On
        } else {
            PlanMode::Off
        }
    }

    pub(crate) fn switch(&self, mode: PlanMode) {
        match mode {
            PlanMode::On => self.gate.enter(&self.session_id, PlanScope::new()),
            PlanMode::Off => drop(self.gate.leave(&self.session_id)),
        }
        assert_eq!(self.mode(), mode, "plan mode switched");
    }

    pub(crate) fn notice(&self, mode: PlanMode) -> String {
        let instructions = match mode {
            PlanMode::On => PLAN,
            PlanMode::Off => default_instructions(self.model),
        };
        let notice = format!("{OPEN_TAG}{instructions}{CLOSE_TAG}");
        assert_eq!(noticed(&notice), Some(mode), "the notice round-trips");
        notice
    }

    pub(crate) fn restore(&self, history: &[ResponseItem]) {
        let latest = history.iter().rev().find_map(|item| match item {
            ResponseItem::Message {
                role: MessageRole::Developer,
                content,
                ..
            } => match content.as_slice() {
                [ContentItem::InputText { text }] => noticed(text),
                _ => None,
            },
            _ => None,
        });
        if latest == Some(PlanMode::On) {
            self.switch(PlanMode::On);
        }
    }
}

pub(crate) const fn notice_prefix() -> &'static str {
    OPEN_TAG
}

fn noticed(text: &str) -> Option<PlanMode> {
    let instructions = text.strip_prefix(OPEN_TAG)?.strip_suffix(CLOSE_TAG)?;
    Some(if instructions.starts_with(PLAN_HEADING) {
        PlanMode::On
    } else {
        PlanMode::Off
    })
}

const fn default_instructions(model: Model) -> &'static str {
    match model {
        Model::Sol62 | Model::Astra62 | Model::Astra63 | Model::Terra => DEFAULT_SOL_62,
        Model::Sol | Model::Astra | Model::Luna => DEFAULT_SOL,
        _ => DEFAULT,
    }
}
