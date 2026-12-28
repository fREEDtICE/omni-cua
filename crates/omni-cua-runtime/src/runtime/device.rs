//! Optional capabilities of a cooperating device. A platform must decline
//! unsupported queries rather than emulating them by activating a window.
use super::{access::Scope, storage::Outcome};
use crate::{DeviceNodeError, planner::Agent};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Region {
    ActiveWindow,
    FocusedElement,
}

#[derive(Debug, Clone, Serialize)]
pub struct Node {
    pub node_ref: String,
    pub role: String,
    pub name: String,
    pub value: Option<String>,
    pub path: Vec<String>,
    pub bounds: [i32; 4],
    pub enabled: bool,
    pub writable: bool,
    #[serde(skip)]
    pub sensitive: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct Tree {
    pub application: String,
    pub window: String,
    pub version: u64,
    pub sampled_ms: u64,
    pub truncated: bool,
    pub nodes: Vec<Node>,
}

impl Tree {
    pub(super) fn filter(&mut self, role: Option<&str>, name: Option<&str>) {
        self.nodes.retain_mut(|node| {
            if node.sensitive {
                node.name = "[REDACTED]".into();
                node.path.clear();
                node.value = None;
                node.writable = false;
            }
            role.is_none_or(|r| r == node.role) && name.is_none_or(|n| n == node.name)
        });
        if self.nodes.len() > 64 {
            self.truncated = true;
            self.nodes.truncate(64)
        }
    }
}

#[derive(Debug)]
pub struct SetValue<'a> {
    pub application: &'a str,
    pub window: &'a str,
    pub version: u64,
    pub node_ref: &'a str,
    pub value: &'a str,
    pub generation: &'a str,
    pub operation_id: &'a str,
}

#[async_trait]
pub trait SemanticDevice: Send + Sync {
    /// Only return Some when background targeting and scoped revocation
    /// are guaranteed. Use a stable application identity across windows.
    fn isolated_app(&self) -> Option<String> {
        None
    }
    fn can_write(&self) -> bool {
        false
    }
    fn can_share_with_model(&self, _model: &str) -> bool {
        false
    }
    async fn read(&self, region: Region) -> Result<Tree, DeviceNodeError>;
    /// Revalidate the snapshot, ownership, generation and enabled state at
    /// execution time. No focus, clipboard, or global input under an app grant.
    async fn set_value(&self, command: SetValue<'_>) -> Result<(), DeviceNodeError>;
    async fn revoke(&self, scope: &Scope, generation: &str) -> Result<(), DeviceNodeError>;
}

/// Supplied by the device, never by the Planner. The same protected
/// object must have one identifier across applications and channels.
#[derive(Debug)]
pub struct BusinessObject {
    pub id: String,
    pub message_only: bool,
}

#[derive(Debug, Clone)]
pub struct EvidenceFact {
    pub operation_id: String,
    pub object: String,
    pub conclusion: Outcome,
}

pub(super) fn role_allowed(node: &dyn crate::DeviceNode, agent: Agent, model: &str) -> bool {
    if node.device_key().is_empty() {
        return false;
    }
    let vision = node.physical_input_available();
    let ax = node
        .semantics()
        .is_some_and(|s| s.can_write() && s.can_share_with_model(model));
    match agent {
        Agent::Ax => ax,
        Agent::Vision => vision,
        Agent::Hybrid => vision && ax,
    }
}

#[cfg(test)]
mod checks;
