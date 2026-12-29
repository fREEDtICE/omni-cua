//! A device acknowledgment proves only a device action. Protected effects
//! need an independently verified prerequisite and a separate settlement.
use super::{Driver, Failure, Operation, Outcome, Scope, storage::digest};
use crate::planner::{Agent, Dispatch, Status, refs_valid};
use omni_cua_protocol::{AtomErrorCode, AtomOp, AtomReceipt};

impl Driver<'_> {
    pub(super) fn unresolved(&self) -> Result<bool, Failure> {
        let ops = self.operations()?;
        let app = self
            .node
            .semantics()
            .and_then(|s| s.isolated_app())
            .and_then(|a| Scope::App(a).application());
        let run = self.control.lock();
        let t = &run.state.task;
        let intent = t.intent();
        let independent = run.state.operations.is_empty()
            && t.accepted.is_empty()
            && t.amendments.is_empty()
            && environment_read(&t.goal)
            && !self.evidence.frame_id.is_empty();
        Ok(ops.iter().filter(|o| o.state.unresolved()).any(|o| {
            run.state.operations.contains(&o.operation_id)
                || o.intent == intent
                || (o.blocks(app.as_ref()) && !(independent && o.message_only))
        }))
    }

    pub(super) fn prerequisite(&self, dispatch: &Dispatch) -> bool {
        let refs = &dispatch.evidence_refs;
        let r = self.control.lock();
        !refs.is_empty()
            && refs_valid(refs, &self.evidence.delivered)
            && refs.iter().all(|id| {
                r.state
                    .task
                    .checklist
                    .items
                    .values()
                    .any(|c| c.status == Status::Verified && c.evidence_refs.contains(id))
            })
    }

    pub(super) fn protected_target(
        &self,
        dispatch: &Dispatch,
        atoms: &[AtomOp],
        baseline: u64,
    ) -> Result<(Option<String>, bool), Failure> {
        let target = self.node.business_object(atoms);
        if dispatch.irreversible || target.is_some() {
            let fresh = self
                .evidence
                .image
                .as_ref()
                .is_some_and(|f| f.packet.frame_seq == baseline);
            if !fresh || !self.prerequisite(dispatch) {
                return Err("missing or stale prerequisite evidence");
            }
        }
        if let Some(target) = target {
            if target.id.is_empty() {
                return Err("missing business identity");
            }
            return Ok((Some(target.id), target.message_only));
        }
        let goal = self.control.lock().state.task.effective();
        Ok((
            dispatch.irreversible.then(|| digest(&goal)),
            message_only(&goal, atoms),
        ))
    }
}

impl Driver<'_> {
    pub(super) async fn before_input(
        &mut self,
        role: Agent,
        physical: bool,
        baseline: u64,
        protected: bool,
    ) -> Result<(), Failure> {
        if physical && (self.recheck_window().await? || self.evidence.image.is_none()) {
            return Err("foreground changed; locate target again");
        }
        if protected
            && self
                .frames
                .as_ref()
                .and_then(|rx| rx.borrow().as_ref().map(|f| f.frame_seq))
                != Some(baseline)
        {
            return Err("prerequisite evidence expired");
        }
        self.valid()?;
        if !self.lease.as_ref().is_some_and(|l| l.valid())
            || self.session.models.agent(self.node, role).is_none()
        {
            return Err("write authorization expired");
        }
        Ok(())
    }
    pub(super) fn apply_receipts(
        &self,
        id: &str,
        atoms: &[AtomOp],
        receipts: Option<&[AtomReceipt]>,
    ) -> Result<(bool, usize, bool), Failure> {
        let missing = super::agent::is_launch(atoms)
            && matches!(receipts, Some([r]) if !r.ok && r.error_code==Some(AtomErrorCode::AppNotFound));
        let (ok, count) = if let Some(receipts) = receipts {
            let count = receipts
                .iter()
                .zip(atoms)
                .enumerate()
                .take_while(|(i, (r, a))| {
                    r.ok && r.error_code.is_none() && r.index == *i && r.op == a.op_name()
                })
                .count();
            (count == atoms.len() && count == receipts.len(), count)
        } else {
            (true, 1)
        };
        self.session
            .models
            .store
            .update(&self.session.device, id, |o| {
                o.executed = count;
                o.state = if missing {
                    Outcome::NotExecuted
                } else if ok && !o.business {
                    Outcome::Confirmed
                } else {
                    Outcome::Unknown
                };
                Ok(())
            })?;
        Ok((ok, count, missing))
    }
    pub(super) async fn register(&mut self, operation: Operation) -> Result<u32, Failure> {
        let op = operation.operation_id.clone();
        let step = {
            let mut run = self.control.lock();
            if !run.valid(self.epoch) || run.state.dry_run {
                return Err("writes forbidden");
            }
            if run
                .state
                .max_steps
                .is_some_and(|n| run.state.task.usage.steps >= n)
            {
                return Err("action limit reached");
            }
            run.state.task.usage.steps += 1;
            run.state.steps += 1;
            run.state.operations.push(op.clone());
            run.state.steps
        };
        self.control.save().await?;
        self.valid()?;
        self.session.models.store.register(operation)?;
        self.pending_op = Some((op, false));
        self.lease.as_mut().ok_or("no lease")?.dirty = true;
        Ok(step)
    }
}

// A trusted device classification takes precedence. Without it, identify
// only explicit, single-purpose communication goals. Never infer a business
// effect from a key, click, text content or model assertion. Navigation has
// an independent scope even during a communication task.
fn message_only(goal: &str, atoms: &[AtomOp]) -> bool {
    if atoms.iter().any(|a| {
        matches!(a, AtomOp::Wheel { .. } | AtomOp::OsOpen { .. })
            || matches!(a,AtomOp::TextInput{text} if text.contains(char::is_control))
    }) {
        return false;
    }
    let source = normalize(goal);
    let Some(object) = strip(&source, &["发送", "转发", "发出", "send ", "forward "]) else {
        return false;
    };
    let reports = ["周报", "日报", "月报", "报告", "weekly report", "report"];
    let messages = ["邮件", "消息", "通知", "email", "message"];
    reports.contains(&object) || messages.contains(&object)
}
fn strip<'a>(s: &'a str, words: &[&str]) -> Option<&'a str> {
    words.iter().find_map(|w| s.strip_prefix(w)).map(str::trim)
}
fn normalize(goal: &str) -> String {
    let text = goal
        .trim()
        .trim_end_matches(['?', '？', '。', '.'])
        .to_lowercase();
    strip(&text, &["请", "please "]).unwrap_or(&text).to_owned()
}
fn environment_read(goal: &str) -> bool {
    let text = normalize(goal);
    let verbs = ["查看", "查询", "读取", "显示", "告诉我"];
    let query = strip(&text, &verbs)
        .or_else(|| strip(&text, &["what is ", "show ", "read ", "check "]))
        .unwrap_or(&text);
    let when = ["当前的", "当前", "现在的", "现在", "系统"];
    let object = strip(query, &when)
        .or_else(|| strip(query, &["the current ", "current ", "the "]))
        .unwrap_or(query);
    let clock = [
        "时间",
        "几点",
        "几点了",
        "日期",
        "星期",
        "时区",
        "time",
        "date",
        "what time is it",
        "time zone",
    ];
    let device = [
        "电量",
        "操作系统版本",
        "屏幕分辨率",
        "battery level",
        "screen resolution",
        "os version",
    ];
    clock.contains(&object) || device.contains(&object)
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_standalone_environment_queries_are_independent() {
        let typed = [AtomOp::TextInput {
            text: "hello".into(),
        }];
        assert!(message_only("请发送邮件", &typed));
        for goal in [
            "发送邮件并修改时区",
            "修改系统时间",
            "send email and reboot",
        ] {
            assert!(!message_only(goal, &typed))
        }
        assert!(!message_only("发送邮件", &[AtomOp::Wheel { dx: 0, dy: 1 }]));
        for query in ["请读取当前电量", "What is the current date?", "查询时区"] {
            assert!(environment_read(query));
        }
        for query in [
            "查询邮件是否发出",
            "查看时间并重发",
            "read delivery time",
            "昨日订单",
            "再次付款",
        ] {
            assert!(!environment_read(query));
        }
    }
}
