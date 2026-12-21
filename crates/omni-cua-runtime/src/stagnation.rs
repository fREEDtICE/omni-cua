use omni_cua_protocol::SseEvent;

/// Detects consecutive zero-change action steps and trips `TaskStagnated`
/// (`docs/02-e2e-test-plan.md` E2E-14).
///
/// Hard invariant: NEVER produces `TaskCompleted` when stagnant.
#[derive(Debug, Clone, PartialEq)]
pub struct StagnationGuard {
    max_stagnant_steps: u32,
    zero_change_threshold: f32,
    consecutive_stagnant: u32,
}

impl StagnationGuard {
    pub fn new(max_stagnant_steps: u32, zero_change_threshold: f32) -> Self {
        Self {
            max_stagnant_steps: max_stagnant_steps.max(1),
            zero_change_threshold: zero_change_threshold.max(0.0),
            consecutive_stagnant: 0,
        }
    }

    pub fn consecutive_stagnant(&self) -> u32 {
        self.consecutive_stagnant
    }

    /// Resets the consecutive stagnation counter (e.g. when a new user steer/subgoal arrives).
    pub fn reset(&mut self) {
        self.consecutive_stagnant = 0;
    }

    /// Observes the post-action screen `changed_ratio`. Returns `Some(SseEvent::TaskStagnated)`
    /// once `consecutive_stagnant >= max_stagnant_steps`.
    pub fn observe_step(
        &mut self,
        changed_ratio: f32,
        total_steps: u32,
        total_elapsed_ms: u64,
    ) -> Option<SseEvent> {
        if !changed_ratio.is_finite() || changed_ratio <= self.zero_change_threshold {
            self.consecutive_stagnant = self.consecutive_stagnant.saturating_add(1);
            if self.consecutive_stagnant >= self.max_stagnant_steps {
                return Some(SseEvent::TaskStagnated {
                    reason: format!(
                        "UI stayed unchanged for {} consecutive steps",
                        self.consecutive_stagnant
                    ),
                    total_steps,
                    total_elapsed_ms,
                });
            }
            None
        } else {
            self.consecutive_stagnant = 0;
            None
        }
    }
}
