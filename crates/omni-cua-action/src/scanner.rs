use async_trait::async_trait;
use omni_cua_protocol::{ScanRequest, ScanResult};
use thiserror::Error;

/// Error produced during read-only OS environment scanning.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ScanError {
    #[error("scanner permission denied: {0}")]
    PermissionDenied(String),
    #[error("scanner backend failed: {0}")]
    Backend(String),
}

/// Pure read-only OS environment scanner (`docs/01-architecture-design.md` §4.1).
#[async_trait]
pub trait SystemScanner: Send + Sync {
    async fn scan(&self, req: &ScanRequest) -> Result<ScanResult, ScanError>;
}
