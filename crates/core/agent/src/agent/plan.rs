use nanocode_sync::oneshot;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PlanMode {
    Off,
    On,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PlanVerdict {
    Approved,
    KeepPlanning { feedback: Option<String> },
}

pub struct PlanReview {
    plan: String,
    plan_file: Option<String>,
    reply: oneshot::Sender<PlanVerdict>,
}

impl PlanReview {
    #[must_use]
    pub fn new(
        plan: impl Into<String>,
        plan_file: Option<String>,
    ) -> (Self, oneshot::Receiver<PlanVerdict>) {
        let plan = plan.into();
        assert!(
            plan_file.as_deref().is_none_or(|path| !path.is_empty()),
            "a plan file has a path"
        );
        let (reply, verdict) = oneshot::channel();
        (
            Self {
                plan,
                plan_file,
                reply,
            },
            verdict,
        )
    }

    #[must_use]
    pub fn plan(&self) -> &str {
        &self.plan
    }

    #[must_use]
    pub fn plan_file(&self) -> Option<&str> {
        self.plan_file.as_deref()
    }

    #[must_use]
    pub fn is_abandoned(&self) -> bool {
        self.reply.is_closed()
    }

    pub fn answer(self, verdict: PlanVerdict) -> bool {
        self.reply.send(verdict).is_ok()
    }
}

impl std::fmt::Debug for PlanReview {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PlanReview")
            .field("plan_bytes", &self.plan.len())
            .field("plan_file", &self.plan_file)
            .finish_non_exhaustive()
    }
}
