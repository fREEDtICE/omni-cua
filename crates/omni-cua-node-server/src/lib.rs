//! Optional standalone remote `DeviceNode` server crate (`docs/01-architecture-design.md` §2.2).

use omni_cua_failpoints::failpoints_enabled;
use omni_cua_protocol::{AtomOp, PROTOCOL_VERSION};

/// Returns structured health metadata for black-box smoke verification.
pub fn health_payload() -> serde_json::Value {
    serde_json::json!({
        "binary": "omni-cua-node-server",
        "role": "device_node_server",
        "version": env!("CARGO_PKG_VERSION"),
        "protocol_version": PROTOCOL_VERSION,
        "atom_primitive_count": AtomOp::PRIMITIVE_COUNT,
        "failpoints_enabled": failpoints_enabled(),
    })
}
