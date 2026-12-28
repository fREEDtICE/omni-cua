//! Arbitration is by physical device and, only on isolating backends, by app.
//! An outstanding ticket owns its queue entry even when the await is dropped.
use super::{
    control::{Control, Run},
    id, lock,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex, OnceLock, Weak},
    time::Duration,
};
use tokio::{sync::watch, time::Instant};

#[derive(Copy, Clone, Default, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Preference {
    #[default]
    Manual,
    Cancel,
    Idle {
        seconds: u32,
    },
}

#[derive(Debug, PartialEq, Eq, Clone)]
pub enum Scope {
    Device,
    App(String),
}
impl Scope {
    pub fn application(&self) -> Option<String> {
        match self {
            Self::Device => None,
            Self::App(a) => Some(super::storage::digest(a)),
        }
    }
    fn conflicts(&self, other: &Self) -> bool {
        self == other || matches!(self, Self::Device) || matches!(other, Self::Device)
    }
}

#[derive(Debug, Clone)]
pub enum Input {
    Movement,
    Injected,
    /// A backend supplies the identity at the time of genuine input. Never
    /// forward key data. None means that ownership could not be established.
    User {
        app: Option<String>,
    },
    Activity,
}

struct Entry {
    key: String,
    scope: Scope,
    owner: Weak<Mutex<Run>>,
    goal: String,
    permit: Option<u64>,
}

#[derive(Default)]
struct State {
    queue: VecDeque<Entry>,
    active: Vec<Entry>,
    blocked: Vec<Scope>,
    held: Vec<Scope>,
    epoch: u64,
    deadline: Option<Instant>,
    preference: Preference,
    idle_available: bool,
}

impl State {
    fn held(&self, e: &Entry) -> bool {
        e.permit != Some(self.epoch) && self.held.iter().any(|s| s.conflicts(&e.scope))
    }
    fn poll(&mut self, key: &str) -> Result<bool, &'static str> {
        let index = self
            .queue
            .iter()
            .position(|e| e.key == key)
            .ok_or("authorization withdrawn")?;
        let entry = &self.queue[index];
        if self.blocked.iter().any(|s| s.conflicts(&entry.scope)) {
            return Err("device stop not confirmed");
        }
        if self.held(entry) {
            if self.preference == Preference::Cancel {
                return Err(super::CANCEL);
            }
            return Ok(false);
        }
        let conflicts = |e: &Entry| e.scope.conflicts(&entry.scope);
        if self.active.iter().any(conflicts)
            || self
                .queue
                .iter()
                .take(index)
                .any(|e| !self.held(e) && conflicts(e))
        {
            return Ok(false);
        }
        if let Some(entry) = self.queue.remove(index) {
            self.active.push(entry)
        }
        Ok(true)
    }

    fn reset_idle(&mut self) {
        self.deadline = match self.preference {
            Preference::Idle { seconds } if self.idle_available && seconds > 0 => {
                Some(Instant::now() + Duration::from_secs(seconds.into()))
            }
            _ => None,
        };
    }
}

pub(super) struct Gate {
    state: Mutex<State>,
    change: watch::Sender<()>,
}
impl Gate {
    pub fn for_device(device: &str) -> Arc<Self> {
        static GATES: OnceLock<Mutex<HashMap<String, Arc<Gate>>>> = OnceLock::new();
        lock(GATES.get_or_init(Default::default))
            .entry(device.to_string())
            .or_insert_with(|| {
                Arc::new(Self {
                    state: Mutex::default(),
                    change: watch::channel(()).0,
                })
            })
            .clone()
    }
    pub fn preferences(&self, policy: Preference, idle: bool) {
        let mut s = lock(&self.state);
        s.preference = policy;
        s.idle_available = idle;
        s.reset_idle();
        self.change.send_replace(());
    }
    pub fn permit(&self) -> u64 {
        lock(&self.state).epoch
    }
    pub fn input(&self, input: Input) {
        let mut s = lock(&self.state);
        let scope = match input {
            Input::Injected => return,
            Input::Movement | Input::Activity => {
                s.reset_idle();
                self.change.send_replace(());
                return;
            }
            Input::User { app } => app.map_or(Scope::Device, Scope::App),
        };
        s.epoch += 1;
        // A click while a full-device owner is active takes over the device.
        let scope = if s.active.iter().any(|e| e.scope == Scope::Device) {
            Scope::Device
        } else {
            scope
        };
        if !s.held.contains(&scope) {
            s.held.push(scope.clone())
        }
        s.reset_idle();
        let mut victims = Vec::new();
        for e in s.active.iter().chain(
            s.queue
                .iter()
                .filter(|_| s.preference == Preference::Cancel),
        ) {
            if e.scope.conflicts(&scope)
                && let Some(owner) = e.owner.upgrade()
            {
                victims.push((Control(owner), e.goal.clone()))
            }
        }
        drop(s);
        for (victim, goal) in victims {
            let mut r = victim.lock();
            if r.open() && r.state.task.goal_id == goal {
                r.cancelled = true;
                r.stop()
            }
        }
        self.change.send_replace(());
    }
    pub fn release(&self) {
        let mut s = lock(&self.state);
        s.held.clear();
        s.deadline = None;
        self.change.send_replace(());
    }
    pub async fn acquire(
        self: &Arc<Self>,
        scope: Scope,
        owner: &Control,
        permit: Option<u64>,
    ) -> Result<Lease, &'static str> {
        let mut wake = self.change.subscribe();
        let lease = Lease {
            gate: self.clone(),
            key: id(),
            scope: scope.clone(),
            dirty: false,
        };
        let goal = owner.lock().state.task.goal_id.clone();
        lock(&self.state).queue.push_back(Entry {
            goal,
            key: lease.key.clone(),
            scope,
            owner: Arc::downgrade(&owner.0),
            permit,
        });
        loop {
            let deadline = {
                let mut state = lock(&self.state);
                if state.deadline.is_some_and(|d| d <= Instant::now()) {
                    state.held.clear();
                    state.deadline = None;
                    self.change.send_replace(());
                }
                if state.poll(&lease.key)? {
                    return Ok(lease);
                }
                state.deadline
            };
            if let Some(d) = deadline {
                tokio::select! {_ =wake.changed()=>{},_=tokio::time::sleep_until(d)=>{}}
            } else {
                let _ = wake.changed().await;
            }
        }
    }
}

pub(super) struct Lease {
    gate: Arc<Gate>,
    key: String,
    pub scope: Scope,
    pub dirty: bool,
}

impl Lease {
    pub fn valid(&self) -> bool {
        let s = lock(&self.gate.state);
        s.active.iter().any(|e| e.key == self.key && !s.held(e))
    }
}
impl Drop for Lease {
    fn drop(&mut self) {
        let mut s = lock(&self.gate.state);
        s.queue.retain(|e| e.key != self.key);
        s.active.retain(|e| e.key != self.key);
        if self.dirty {
            s.blocked.push(self.scope.clone())
        }
        self.gate.change.send_replace(());
    }
}
