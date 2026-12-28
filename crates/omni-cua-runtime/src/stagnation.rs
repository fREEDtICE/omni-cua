/// Counts quiet post-action observations for advisory feedback only.
/// Decisions about progress and stopping belong to the model (E2E-14).
#[derive(Debug, Clone, PartialEq)]
pub struct StagnationGuard {
    max_stagnant_steps: u32,
    consecutive_stagnant: u32,
}

impl StagnationGuard {
    pub fn new(max_stagnant_steps: u32) -> Self {
        Self {
            max_stagnant_steps: max_stagnant_steps.max(1),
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

    /// Emit one reminder at the configured threshold. Never terminate a task.
    pub fn observe_step(&mut self, repeated: bool) -> bool {
        if repeated {
            self.consecutive_stagnant = self.consecutive_stagnant.saturating_add(1);
            self.consecutive_stagnant == self.max_stagnant_steps
        } else {
            self.reset();
            false
        }
    }
}
