use super::{device::role_allowed, storage::Store};
use crate::{DeviceNode, config::WireModelConfig, planner::Agent};
use omni_cua_model::{ModelTransport, OpenAiCompatibleTransport};
use serde::Deserialize;
use std::{collections::HashMap, path::Path, sync::Arc};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    roles: Roles,
    models: HashMap<String, Binding>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Roles {
    planner: String,
    vision: Option<String>,
    ax: Option<String>,
    hybrid: Option<String>,
}

#[derive(Deserialize)]
struct Binding {
    capabilities: Vec<String>,
    #[serde(flatten)]
    config: WireModelConfig,
}

pub(super) struct Models {
    pub planner: Arc<OpenAiCompatibleTransport>,
    agents: Vec<(Agent, Arc<OpenAiCompatibleTransport>)>,
    names: Roles,
    keys: Vec<String>,
    initial_keys: Vec<String>,
    pub store: Arc<Store>,
}

impl Models {
    pub fn load(path: &Path) -> Result<Self, &'static str> {
        let file = crate::archive::disk::reader(path).map_err(|_| "cannot read role models")?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let m = file.metadata().map_err(|_| "cannot verify role models")?;
            if m.uid() != rustix::process::geteuid().as_raw() || m.mode() & 0o077 != 0 {
                return Err("role models must be private to this account (chmod 600)");
            }
        }
        let raw = std::io::read_to_string(file).map_err(|_| "cannot read role models")?;
        let document: toml::Value = toml::from_str(&raw).map_err(|_| "invalid role models")?;
        let allowed = [
            "capabilities",
            "model",
            "base_url",
            "provider",
            "coord_space",
            "api_key_env",
            "image_max_long_edge",
            "stream",
            "request_timeout_secs",
            "context_window",
            "max_context_images",
            "thinking",
        ];
        for binding in document
            .get("models")
            .and_then(toml::Value::as_table)
            .ok_or("missing models")?
            .values()
        {
            if binding
                .as_table()
                .is_none_or(|b| b.keys().any(|k| !allowed.contains(&k.as_str())))
            {
                return Err("unsupported role configuration field");
            }
        }
        let Config { roles, models } = document.try_into().map_err(|_| "invalid role models")?;
        let mut pool = HashMap::new();
        let mut keys = vec![];
        for (name, b) in models {
            let m = b
                .config
                .into_transport()
                .map_err(|_| "invalid role binding")?;
            let cfg = m.config();
            let url = reqwest::Url::parse(&cfg.base_url).map_err(|_| "invalid model URL")?;
            let local = matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
            if !url.username().is_empty()
                || url.password().is_some()
                || url.query().is_some()
                || url.fragment().is_some()
                || !local
                    && (url.scheme() != "https"
                        || cfg
                            .api_key_env
                            .as_deref()
                            .is_none_or(|k| k.trim().is_empty()))
                || cfg
                    .api_key_env
                    .as_deref()
                    .is_some_and(|k| k.trim() != k || k.is_empty())
                || cfg.coord_space != omni_cua_protocol::CoordSpace::Normalized1
            {
                return Err("invalid endpoint, credential reference or coordinates");
            }
            if m.action_format() != omni_cua_model::ActionFormat::Json {
                return Err("role output format is fixed");
            }
            if let Some(k) = &m.config().api_key_env {
                keys.push(k.clone())
            }
            pool.insert(name, (Arc::new(m), b.capabilities));
        }
        let resolve = |name: &str, needs: &[&str]| {
            let (model, caps) = pool.get(name)?;
            if needs.iter().any(|c| !caps.iter().any(|s| s == c)) {
                return None;
            }
            if let Some(key) = &model.config().api_key_env
                && std::env::var(key).unwrap_or_default().trim().is_empty()
            {
                return None;
            }
            Some(model.clone())
        };
        let planner = resolve(&roles.planner, &["text", "image", "json"])
            .ok_or("Planner requires text, image and JSON")?;
        let mut agents = vec![];
        for (role, name, needs) in [
            (
                Agent::Vision,
                roles.vision.clone(),
                &["text", "image", "vision"][..],
            ),
            (Agent::Ax, roles.ax.clone(), &["text", "ax"][..]),
            (
                Agent::Hybrid,
                roles.hybrid.clone(),
                &["text", "image", "vision", "ax"][..],
            ),
        ] {
            if let Some(name) = name
                && let Some(model) = resolve(&name, needs)
                && model.config().stream
            {
                agents.push((role, model))
            }
        }
        let root = path
            .parent()
            .ok_or("invalid model directory")?
            .join("runtime-state");
        Ok(Self {
            planner,
            names: roles,
            agents,
            initial_keys: keys
                .iter()
                .flat_map(|key| crate::task_context::resolve_exact_secrets(Some(key)))
                .collect(),
            keys,
            store: Store::for_session(&root),
        })
    }
    pub fn available(&self, node: &dyn DeviceNode) -> Vec<Agent> {
        if !self.store.writable() {
            return vec![];
        }
        self.agents
            .iter()
            .filter(|(role, m)| role_allowed(node, *role, &m.config().model))
            .map(|(role, _)| *role)
            .collect()
    }
    pub fn agent(
        &self,
        node: &dyn DeviceNode,
        agent: Agent,
    ) -> Option<Arc<OpenAiCompatibleTransport>> {
        if !self.store.writable() {
            return None;
        }
        self.agents
            .iter()
            .find(|(a, m)| *a == agent && role_allowed(node, *a, &m.config().model))
            .map(|(_, m)| m.clone())
    }
    pub fn redacted<T: serde::Serialize + serde::de::DeserializeOwned>(
        &self,
        value: T,
    ) -> Result<T, &'static str> {
        let text = serde_json::to_string(&value).map_err(|_| "event encoding failed")?;
        let safe = self.clean(&text);
        if safe == text {
            return Ok(value);
        }
        serde_json::from_str(&safe).map_err(|_| "unsafe event suppressed")
    }
    pub fn alias(&self, agent: Option<Agent>) -> Option<&str> {
        match agent {
            None => Some(&self.names.planner),
            Some(Agent::Vision) => self.names.vision.as_deref(),
            Some(Agent::Ax) => self.names.ax.as_deref(),
            Some(Agent::Hybrid) => self.names.hybrid.as_deref(),
        }
    }
    pub fn secrets(&self) -> Vec<String> {
        self.keys
            .iter()
            .flat_map(|key| crate::task_context::resolve_exact_secrets(Some(key)))
            .chain(self.initial_keys.iter().cloned())
            .collect()
    }
    pub fn clean(&self, text: &str) -> String {
        let keys = self.secrets();
        crate::redact_secrets(text, &keys.iter().map(String::as_str).collect::<Vec<_>>())
    }
}
