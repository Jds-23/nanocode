use std::sync::Arc;

use nanocode_agent_core::{NanocodeError, PlanMode, PlanReview, PlanVerdict, Result, WeakAgent};
use nanocode_sync::{Atom, Notify, Slot};
use nanocode_tool_host::plan::{PlanGate, PlanScope};
use serde_json::Value;

use crate::{ClaudeToolReply, ClaudeTools, ToolDefinition, ToolResultContent};

pub(crate) const TOOL_NAME: &str = "ExitPlanMode";
const TEXTS_JSON: &str = include_str!("../prompts/plan-mode.json");
const PLAN_FILE: &str = "{plan_file}";
const PLAN: &str = "{plan}";
const FEEDBACK: &str = "{feedback}";
const PLANS_DIRECTORY: &str = "plans";
const PLAN_FILE_EXTENSION: &str = "md";

#[derive(serde::Deserialize)]
struct Texts {
    enter: String,
    exit: String,
    exit_plan_file: String,
    approved: String,
    rejected: String,
    rejected_feedback: String,
    missing: String,
    tool: Value,
}

fn texts() -> &'static Texts {
    static TEXTS: std::sync::LazyLock<Texts> = std::sync::LazyLock::new(|| {
        let texts: Texts =
            serde_json::from_str(TEXTS_JSON).expect("the pinned plan mode texts are valid JSON");
        assert_eq!(
            texts.enter.matches(PLAN_FILE).count(),
            1,
            "one plan file in the reminder"
        );
        assert!(
            texts.exit.starts_with(EXITED),
            "the exit notice names itself"
        );
        assert!(
            texts.enter.starts_with(ENTERED),
            "the reminder names itself"
        );
        texts
    });
    &TEXTS
}

const EXITED: &str = "## Exited Plan Mode";
const ENTERED: &str = "Plan mode is active.";
pub(crate) const NOTICE_MARKS: [&str; 2] = [ENTERED, EXITED];

fn enter_parts() -> (&'static str, &'static str) {
    texts()
        .enter
        .split_once(PLAN_FILE)
        .expect("the reminder names its plan file once")
}

pub(crate) fn tool_definition() -> ToolDefinition {
    let definition: ToolDefinition = serde_json::from_value(texts().tool.clone())
        .expect("the pinned ExitPlanMode definition is a Claude tool");
    assert_eq!(
        definition.name, TOOL_NAME,
        "the pinned tool is ExitPlanMode"
    );
    definition
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum Noticed {
    Entered(String),
    Exited,
}

pub(crate) fn noticed(text: &str) -> Option<Noticed> {
    let (head, tail) = enter_parts();
    if let Some(path) = text
        .strip_prefix(head)
        .and_then(|rest| rest.strip_suffix(tail))
        .filter(|path| !path.is_empty() && !path.contains('\n'))
    {
        return Some(Noticed::Entered(path.to_owned()));
    }
    text.starts_with(EXITED).then_some(Noticed::Exited)
}

pub(crate) fn notice_prefix(mode: PlanMode) -> String {
    match mode {
        PlanMode::On => enter_parts().0.to_owned(),
        PlanMode::Off => EXITED.to_owned(),
    }
}

pub(crate) struct ClaudePlan {
    gate: Arc<PlanGate>,
    session_id: Arc<str>,
    pending: Slot<PlanReview>,
    posted: Notify,
    agent: Atom<Option<WeakAgent>>,
}

impl ClaudePlan {
    pub(crate) fn new(gate: Arc<PlanGate>, session_id: &str) -> Arc<Self> {
        assert!(!session_id.is_empty(), "plan mode belongs to a session");
        Arc::new(Self {
            gate,
            session_id: Arc::from(session_id),
            pending: Slot::default(),
            posted: Notify::new(),
            agent: Atom::default(),
        })
    }

    pub(crate) fn mode(&self) -> PlanMode {
        if self.gate.planning(&self.session_id) {
            PlanMode::On
        } else {
            PlanMode::Off
        }
    }

    pub(crate) fn plan_file(&self) -> Option<String> {
        self.gate
            .scope(&self.session_id)
            .and_then(|scope| scope.plan_file().map(str::to_owned))
    }

    pub(crate) fn restore(&self, latest: Option<&str>) {
        if let Some(Noticed::Entered(path)) = latest.and_then(noticed) {
            self.gate
                .enter(&self.session_id, PlanScope::with_plan_file(path));
        }
    }

    pub(crate) fn bind(&self, agent: WeakAgent) {
        self.agent.set(Some(agent));
    }

    pub(crate) fn entering(&self) -> Result<(String, String)> {
        let home = nanocode_home::AgentHome::from_env().map_err(|error| {
            NanocodeError::InvalidRequest(format!(
                "plan mode keeps its plan file in the Nanocode home, which is unavailable: {error}"
            ))
        })?;
        let path = home.nanocode_home().join(PLANS_DIRECTORY).join(format!(
            "{}.{PLAN_FILE_EXTENSION}",
            nanocode_platform::uuid_v7()
        ));
        let path = path.to_string_lossy().into_owned();
        let text = texts().enter.replacen(PLAN_FILE, &path, 1);
        assert_eq!(
            noticed(&text),
            Some(Noticed::Entered(path.clone())),
            "the reminder round-trips"
        );
        Ok((text, path))
    }

    pub(crate) async fn leaving(&self) -> String {
        let mut text = texts().exit.clone();
        if let Some(path) = self.plan_file()
            && read_plan(path.clone()).await.is_ok()
        {
            text.push_str(&texts().exit_plan_file.replacen(PLAN_FILE, &path, 1));
        }
        assert_eq!(
            noticed(&text),
            Some(Noticed::Exited),
            "the exit notice round-trips"
        );
        text
    }

    pub(crate) fn enter(&self, path: &str) {
        self.gate
            .enter(&self.session_id, PlanScope::with_plan_file(path));
    }

    pub(crate) fn leave(&self) -> Option<String> {
        self.gate
            .leave(&self.session_id)
            .and_then(|scope| scope.plan_file().map(str::to_owned))
    }

    pub(crate) async fn review(&self) -> Option<PlanReview> {
        loop {
            let notified = self.posted.notified();
            let mut notified = std::pin::pin!(notified);
            notified.as_mut().enable();
            if let Some(review) = self.pending.take().filter(|review| !review.is_abandoned()) {
                return Some(review);
            }
            if self
                .agent
                .read(|agent| agent.as_ref().is_some_and(|agent| !agent.is_live()))
            {
                return None;
            }
            notified.await;
        }
    }

    pub(crate) fn tools(self: &Arc<Self>) -> ClaudeTools {
        if self.mode() == PlanMode::Off {
            return ClaudeTools::new();
        }
        let plan = Arc::clone(self);
        ClaudeTools::new().tool_with_context(tool_definition(), move |_input, _invocation| {
            let plan = Arc::clone(&plan);
            async move { plan.exit_plan_mode().await }
        })
    }

    async fn exit_plan_mode(&self) -> std::result::Result<ClaudeToolReply, String> {
        let Some(path) = self.plan_file() else {
            return Err("Plan mode is off, so there is no plan to approve.".to_owned());
        };
        let Ok(plan) = read_plan(path.clone()).await else {
            return Err(texts().missing.replacen(PLAN_FILE, &path, 1));
        };
        let (review, verdict) = PlanReview::new(plan.clone(), Some(path.clone()));
        if let Some(waiting) = self.pending.put(review)
            && !waiting.is_abandoned()
        {
            drop(self.pending.put(waiting));
            return Err("A plan is already waiting for the user's approval.".to_owned());
        }
        self.posted.notify_waiters();
        match verdict.await {
            Ok(PlanVerdict::Approved) => self.approved(&path, &plan).await,
            Ok(PlanVerdict::KeepPlanning { feedback: None }) | Err(_) => {
                Ok(rejected(texts().rejected.clone()))
            }
            Ok(PlanVerdict::KeepPlanning {
                feedback: Some(feedback),
            }) => Ok(rejected(
                texts().rejected_feedback.replacen(FEEDBACK, &feedback, 1),
            )),
        }
    }

    async fn approved(
        &self,
        path: &str,
        plan: &str,
    ) -> std::result::Result<ClaudeToolReply, String> {
        let agent = self
            .agent
            .read(|agent| agent.as_ref().and_then(WeakAgent::upgrade))
            .ok_or("the agent stopped before the approved plan could switch plan mode off")?;
        agent
            .set_plan_mode(PlanMode::Off)
            .await
            .map_err(|error| format!("the plan was approved, but plan mode stayed on: {error}"))?;
        assert_eq!(
            self.mode(),
            PlanMode::Off,
            "an approved plan leaves plan mode"
        );
        Ok(ClaudeToolReply {
            content: ToolResultContent::Text(
                texts()
                    .approved
                    .replacen(PLAN_FILE, path, 1)
                    .replacen(PLAN, plan, 1),
            ),
            is_error: false,
            metadata: None,
            structured_result: None,
        })
    }
}

fn rejected(text: String) -> ClaudeToolReply {
    ClaudeToolReply {
        content: ToolResultContent::Text(text),
        is_error: true,
        metadata: None,
        structured_result: None,
    }
}

#[cfg(not(target_family = "wasm"))]
async fn read_plan(path: String) -> std::result::Result<String, String> {
    nanocode_platform::spawn_blocking(move || std::fs::read_to_string(path))
        .await
        .map_err(|error| error.to_string())?
        .map_err(|error| error.to_string())
}

#[cfg(target_family = "wasm")]
async fn read_plan(path: String) -> std::result::Result<String, String> {
    Err(format!("{path} cannot be read on this host"))
}
