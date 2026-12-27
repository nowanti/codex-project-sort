#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct DesktopSession {
    pub pid: i32,
    pub since: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DesktopPhase {
    Starting,
    Ready,
    Updating,
}

impl DesktopPhase {
    pub fn from_log(log: &str) -> Self {
        if log.contains("[sparkle] Production Sparkle update event action=install_started") {
            Self::Updating
        } else if log.contains("[startup][renderer] app routes mounted") {
            Self::Ready
        } else {
            Self::Starting
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Activity {
    Idle,
    Busy,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdatePlan {
    Restart(i64),
    Install(i64),
}

impl UpdatePlan {
    pub fn is_update(self) -> bool {
        matches!(self, Self::Install(_))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RestartRequest {
    pub session: DesktopSession,
    pub plan: UpdatePlan,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CountdownAction {
    Hide,
    Show(u8),
    Restart(RestartRequest),
}

#[derive(Debug, Default)]
pub struct RestartCountdown {
    pub request: Option<RestartRequest>,
    pub remaining: u8,
    pub deferred: Option<DesktopSession>,
}

impl RestartCountdown {
    pub fn cancel(&mut self) {
        self.request = None;
        self.remaining = 0;
    }

    pub fn postpone(&mut self, session: DesktopSession) {
        self.deferred = Some(session);
        self.cancel();
    }

    pub fn tick(
        &mut self,
        session: Option<DesktopSession>,
        plan: Option<UpdatePlan>,
        phase: DesktopPhase,
        activity: Activity,
        visible: bool,
    ) -> CountdownAction {
        let (Some(session), Some(plan)) = (session, plan) else {
            self.cancel();
            return CountdownAction::Hide;
        };
        if self.deferred == Some(session)
            || plan.is_update()
            || phase != DesktopPhase::Ready
            || activity != Activity::Idle
            || !visible
        {
            self.cancel();
            return CountdownAction::Hide;
        }
        let next = RestartRequest { session, plan };
        if self.request != Some(next) {
            self.request = Some(next);
            self.remaining = 10;
        } else {
            self.remaining = self.remaining.saturating_sub(1);
        }
        if self.remaining == 0 {
            self.cancel();
            return CountdownAction::Restart(next);
        }
        CountdownAction::Show(self.remaining)
    }
}

pub fn permits_restart(
    target: DesktopSession,
    plan_unchanged: bool,
    current: Option<DesktopSession>,
    phase: DesktopPhase,
    activity: Activity,
) -> bool {
    plan_unchanged && current == Some(target) && phase == DesktopPhase::Ready && activity == Activity::Idle
}
