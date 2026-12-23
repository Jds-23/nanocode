use nanocode::agent::Agent;
use nanocode_agent::{PlanMode, PlanReview, PlanVerdict};
use nanocode_tui::{
    picker::{Picker, PickerItem},
    transcript::NoticeLevel,
};

use crate::app::{App, AppEvent, Overlay, PickerPurpose};

const IMPLEMENT_TITLE: &str = "Implement this plan?";
const IMPLEMENT_YES: &str = "Yes, implement this plan";
const IMPLEMENT_NO: &str = "No, stay in Plan mode";
const IMPLEMENT_MESSAGE: &str = "Implement the plan.";
const PROPOSED_OPEN: &str = "<proposed_plan>";
const PROPOSED_CLOSE: &str = "</proposed_plan>";
const REVIEW_APPROVE: usize = 0;
const REVIEW_KEEP: usize = 1;
const REVIEW_FEEDBACK: usize = 2;
const IMPLEMENT_ACCEPT: usize = 0;

#[derive(Default)]
pub(crate) struct PlanUi {
    listener: Option<nanocode_executor::JoinHandle<()>>,
    review: Option<PlanReview>,
    feedback: bool,
}

impl Drop for PlanUi {
    fn drop(&mut self) {
        if let Some(listener) = self.listener.take() {
            listener.abort();
        }
    }
}

impl PlanUi {
    fn listen(&mut self, listener: nanocode_executor::JoinHandle<()>) {
        if let Some(previous) = self.listener.replace(listener) {
            previous.abort();
        }
        self.review = None;
        self.feedback = false;
    }

    pub(crate) const fn awaits_feedback(&self) -> bool {
        self.feedback
    }
}

pub(crate) fn proposed_plan(message: &str) -> Option<String> {
    let mut lines = message.lines();
    lines.by_ref().find(|line| line.trim() == PROPOSED_OPEN)?;
    let mut plan = Vec::new();
    for line in lines {
        if line.trim() == PROPOSED_CLOSE {
            return Some(plan.join("\n"));
        }
        plan.push(line);
    }
    None
}

impl App {
    pub(crate) fn plan_mode(&self) -> Option<PlanMode> {
        self.agent.as_ref().and_then(Agent::plan_mode)
    }

    pub(crate) fn listen_for_plans(&mut self) {
        let Some(agent) = self.agent.clone() else {
            return;
        };
        let tx = self.tx.clone();
        let generation = self.generation;
        self.plan.listen(nanocode_platform::spawn_task(async move {
            while let Some(review) = agent.plan_review().await {
                if tx
                    .send(AppEvent::PlanReview { generation, review })
                    .is_err()
                {
                    return;
                }
            }
        }));
    }

    pub(crate) fn plan_command(&mut self, argument: &str) {
        match argument {
            "" if self.plan.review.is_some() => self.show_review(),
            "" => self.toggle_plan(),
            "on" => self.switch_plan(PlanMode::On, false),
            "off" => self.switch_plan(PlanMode::Off, false),
            "status" => self.plan_status(),
            other => self.notice(
                NoticeLevel::Error,
                format!(
                    "unknown /plan argument {other:?}; use /plan on, /plan off or /plan status"
                ),
            ),
        }
    }

    pub(crate) fn toggle_plan(&mut self) {
        match self.plan_mode() {
            Some(PlanMode::On) => self.switch_plan(PlanMode::Off, false),
            Some(PlanMode::Off) | None => self.switch_plan(PlanMode::On, false),
        }
    }

    fn plan_status(&mut self) {
        let status = match self.plan_mode() {
            Some(PlanMode::On) if self.plan.review.is_some() => {
                "plan mode on · a plan waits for your answer; /plan shows it"
            }
            Some(PlanMode::On) => "plan mode on · the agent only reads until you approve its plan",
            Some(PlanMode::Off) => "plan mode off · alt+m or /plan on turns it on",
            None => "plan mode is unavailable on this thread",
        };
        self.flash(status);
    }

    fn switch_plan(&mut self, mode: PlanMode, implement: bool) {
        let Some(agent) = self.agent.clone() else {
            self.flash("wait for the session to start, then switch plan mode");
            return;
        };
        if agent.plan_mode().is_none() {
            self.notice(
                NoticeLevel::Error,
                format!(
                    "plan mode needs the Claude or Codex harness; this thread runs on {}",
                    crate::app::family_label(&self.model.family())
                ),
            );
            return;
        }
        let tx = self.tx.clone();
        let generation = self.generation;
        nanocode_platform::spawn_task(async move {
            let result = agent
                .set_plan_mode(mode)
                .await
                .map_err(|error| error.to_string());
            drop(tx.send(AppEvent::PlanSwitched {
                generation,
                mode,
                implement,
                result,
            }));
        });
    }

    pub(crate) fn plan_switched(
        &mut self,
        mode: PlanMode,
        implement: bool,
        result: Result<(), String>,
    ) {
        if let Err(error) = result {
            self.notice(
                NoticeLevel::Error,
                format!("plan mode did not switch: {error}"),
            );
            return;
        }
        match (mode, implement) {
            (PlanMode::Off, true) => self.deliver_to_main(IMPLEMENT_MESSAGE.to_owned()),
            (PlanMode::Off, false) => self.flash("plan mode off"),
            (PlanMode::On, _) => {
                self.flash("plan mode on · the agent only reads until you approve its plan");
            }
        }
    }

    pub(crate) fn plan_review(&mut self, review: PlanReview) {
        let shown = match review.plan_file() {
            Some(path) => format!("plan ready for review ({path}):\n\n{}", review.plan()),
            None => format!("plan ready for review:\n\n{}", review.plan()),
        };
        self.notice(NoticeLevel::Info, shown);
        self.plan.review = Some(review);
        self.plan.feedback = false;
        self.show_review();
    }

    fn show_review(&mut self) {
        let items = vec![
            PickerItem::choice("Approve").detail("turn plan mode off and implement the plan"),
            PickerItem::choice("Keep planning").detail("stay in plan mode"),
            PickerItem::choice("Keep planning with feedback")
                .detail("type the feedback next; enter sends it"),
        ];
        self.overlay = Some(Overlay::Picker(
            PickerPurpose::PlanReview,
            Picker::new("Approve this plan?", items).footer("enter select · esc decides later"),
        ));
    }

    pub(crate) fn review_picked(&mut self, index: usize) {
        match index {
            REVIEW_APPROVE => self.answer_review(PlanVerdict::Approved),
            REVIEW_KEEP => self.answer_review(PlanVerdict::KeepPlanning { feedback: None }),
            REVIEW_FEEDBACK => {
                self.plan.feedback = true;
                self.flash("type your feedback for the plan; enter sends it");
            }
            _ => {}
        }
    }

    pub(crate) fn plan_feedback(&mut self, text: &str) -> bool {
        if !self.plan.feedback {
            return false;
        }
        let feedback = text.trim();
        self.answer_review(PlanVerdict::KeepPlanning {
            feedback: (!feedback.is_empty()).then(|| feedback.to_owned()),
        });
        true
    }

    fn answer_review(&mut self, verdict: PlanVerdict) {
        self.plan.feedback = false;
        let Some(review) = self.plan.review.take() else {
            return;
        };
        let approved = verdict == PlanVerdict::Approved;
        if !review.answer(verdict) {
            self.flash("the plan review ended before your answer reached it");
            return;
        }
        self.flash(if approved {
            "plan approved · plan mode off"
        } else {
            "the agent keeps planning"
        });
    }

    pub(crate) fn offer_proposed_plan(&mut self, final_message: &str) {
        if self.plan_mode() != Some(PlanMode::On)
            || self.model.family() != nanocode::HarnessFamily::Codex
            || proposed_plan(final_message).is_none()
            || self.overlay.is_some()
        {
            return;
        }
        let items = vec![
            PickerItem::choice(IMPLEMENT_YES).detail("Switch to Default and start coding"),
            PickerItem::choice(IMPLEMENT_NO).detail("Continue planning with the model"),
        ];
        self.overlay = Some(Overlay::Picker(
            PickerPurpose::ProposedPlan,
            Picker::new(IMPLEMENT_TITLE, items).footer("enter select · esc back"),
        ));
    }

    pub(crate) fn proposed_picked(&mut self, index: usize) {
        if index == IMPLEMENT_ACCEPT {
            self.switch_plan(PlanMode::Off, true);
        }
    }

    pub(crate) fn plan_dismissed(&mut self, purpose: &PickerPurpose) {
        if matches!(purpose, PickerPurpose::PlanReview) {
            self.flash("the plan waits for your answer · /plan shows it again");
        }
    }
}
