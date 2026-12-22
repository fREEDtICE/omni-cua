//! Built-in commands compile into a single validated DeviceNode batch.
//! Requests carry arguments only: the caller owns session routing and execution.
use crate::validate_atoms_batch;
use omni_cua_action::{AtomComposer, composer::MAX_GESTURE_DURATION_MS};
use omni_cua_protocol::{AtomOp, KeyCode, NormalizedCoord, PointerButton};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[derive(Debug, Serialize)]
pub struct Command {
    pub name: &'static str,
    pub cli: &'static str,
    pub skill: &'static str,
    pub example: Value,
    pub kind: &'static str,
    pub read_only: bool,
    pub result: &'static str,
}

macro_rules! builtin {
    ($name:ident, $cli:literal, $skill:ident, $example:tt) => {
        Command {
            name: stringify!($name),
            cli: $cli,
            skill: stringify!($skill),
            example: json!($example),
            read_only: matches!(
                stringify!($name),
                "scan_apps" | "scan_device" | "clipboard_get"
            ),
            result: if matches!(stringify!($name), "scan_apps" | "scan_device") {
                "profile"
            } else {
                "receipts"
            },
            kind: if AtomOp::ALL_OP_NAMES.contains(&stringify!($name)) {
                "atom"
            } else {
                "composite"
            },
        }
    };
}

pub fn commands() -> Vec<Command> {
    vec![
        builtin!(pointer_move,"pointer move",pointer,{"x":0.2,"y":0.5}),
        builtin!(pointer_down,"pointer down",pointer,{"button":"left"}),
        builtin!(pointer_up,"pointer up",pointer,{"button":"left"}),
        builtin!(wheel,"pointer wheel",pointer,{"dx":0,"dy":-3}),
        builtin!(key_down,"key down",keyboard,{"key":"shift"}),
        builtin!(key_up,"key up",keyboard,{"key":"shift"}),
        builtin!(text_input,"text input",keyboard,{"text":"hello"}),
        builtin!(clipboard_get, "clipboard get", clipboard, {}),
        builtin!(clipboard_set,"clipboard set",clipboard,{"text":"hello"}),
        builtin!(scan_device, "device scan", device, {}),
        builtin!(scan_apps,"device apps",device,{"query":"calculator"}),
        builtin!(os_open,"open",launch,{"target":{"kind":"app_id","value":"com.apple.calculator"}}),
        builtin!(sleep,"wait",timing,{"ms":100}),
        builtin!(click,"pointer click",pointer,{"x":0.3,"y":0.5}),
        builtin!(drag,"pointer drag",pointer,{"from":[0.2,0.5],"to":[0.8,0.5],"duration_ms":500}),
        builtin!(pinch,"pointer pinch",pointer,{"from":[[0.3,0.5],[0.7,0.5]],"to":[[0.4,0.5],[0.6,0.5]],"duration_ms":300}),
        builtin!(draw_path,"pointer path",pointer,{"points":[[0.2,0.4],[0.3,0.5],[0.4,0.4]],"duration_ms":80}),
        builtin!(press_key,"key press",keyboard,{"key":"escape"}),
        builtin!(key_combo,"key combo",keyboard,{"keys":["primary",{"char":"a"}]}),
        builtin!(execute_atoms,"atoms",pointer,{"atoms":[{"op":"pointer_move","x":0.1,"y":0.5}]}),
    ]
}

pub fn read_skill(name: &str) -> Option<&'static str> {
    match name {
        "pointer" => Some(include_str!("../skills/pointer/SKILL.md")),
        "keyboard" => Some(include_str!("../skills/keyboard/SKILL.md")),
        "clipboard" => Some(include_str!("../skills/clipboard/SKILL.md")),
        "launch" => Some(include_str!("../skills/launch/SKILL.md")),
        "device" => Some(include_str!("../skills/device/SKILL.md")),
        "timing" => Some(include_str!("../skills/timing/SKILL.md")),
        _ => None,
    }
}

type Point = (NormalizedCoord, NormalizedCoord);

#[derive(Deserialize)]
#[serde(
    tag = "name",
    content = "args",
    rename_all = "snake_case",
    deny_unknown_fields
)]
enum Composite {
    Click {
        x: NormalizedCoord,
        y: NormalizedCoord,
    },
    Drag {
        from: Point,
        to: Point,
        duration_ms: u32,
    },
    DrawPath {
        points: Vec<Point>,
        duration_ms: u32,
    },
    Pinch {
        from: [Point; 2],
        to: [Point; 2],
        duration_ms: u32,
    },
    PressKey {
        key: KeyCode,
    },
    KeyCombo {
        keys: Vec<KeyCode>,
    },
    ExecuteAtoms {
        atoms: Vec<Value>,
    },
}

fn duration(ms: u32) -> Result<u32, &'static str> {
    if !(10..=MAX_GESTURE_DURATION_MS).contains(&ms) || ms % 10 != 0 {
        return Err("gesture duration_ms must be a multiple of 10 in 10..=30000");
    }
    Ok(ms)
}

// The wire protocol accepts optional fields; this new command surface rejects misspellings.
fn parse_atom(value: Value) -> Result<AtomOp, &'static str> {
    let atom: AtomOp =
        serde_json::from_value(value.clone()).map_err(|_| "invalid atom arguments")?;
    let canonical = serde_json::to_value(&atom).map_err(|_| "invalid atom")?;
    if let Some(fields) = value.as_object()
        && fields.keys().any(|k| canonical.get(k).is_none())
    {
        return Err("unknown atom field");
    }
    if value
        .get("target")
        .is_some_and(|target| target != &canonical["target"])
    {
        return Err("invalid open target");
    }
    if let AtomOp::OsOpen { target } = &atom {
        use omni_cua_protocol::OpenTarget;
        let (OpenTarget::Url(value) | OpenTarget::AppId(value)) = target;
        if value.trim().is_empty()
            || value.trim_start().starts_with('-')
            || value.chars().any(char::is_control)
        {
            return Err("invalid open target");
        }
        if let OpenTarget::Url(raw) = target {
            let trimmed = raw.trim();
            let url = reqwest::Url::parse(trimmed).map_err(|_| "invalid URL")?;
            if !matches!(url.scheme(), "http" | "https")
                || !url.has_host()
                || !trimmed.split_once("://").is_some_and(|(scheme, rest)| {
                    scheme.eq_ignore_ascii_case(url.scheme())
                        && !rest.starts_with(['/', '\\', '?', '#'])
                })
            {
                return Err("expected an absolute HTTP or HTTPS URL");
            }
        }
    }
    Ok(atom)
}

#[derive(Serialize)]
pub struct CommandPlan {
    atoms: Vec<AtomOp>,
    #[serde(skip)]
    scan: Option<omni_cua_protocol::ScanRequest>,
}

impl std::fmt::Debug for CommandPlan {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CommandPlan")
            .field("atom_count", &self.atoms.len())
            .finish_non_exhaustive()
    }
}

pub fn compile(name: &str, mut args: Value) -> Result<CommandPlan, &'static str> {
    let obj = args.as_object_mut().ok_or("expected an argument object")?;
    let atoms = if AtomOp::ALL_OP_NAMES.contains(&name) {
        if obj.insert("op".into(), json!(name)).is_some() {
            return Err("op is fixed by the command");
        }
        vec![parse_atom(args)?]
    } else {
        let command = serde_json::from_value(json!({"name":name,"args":args}))
            .map_err(|_| "unknown command or invalid arguments")?;
        match command {
            Composite::Click { x, y } => AtomComposer::click(x, y),
            Composite::Drag {
                from,
                to,
                duration_ms,
            } => AtomComposer::drag(from, to, duration(duration_ms)?, PointerButton::Left),
            Composite::Pinch {
                from,
                to,
                duration_ms,
            } => AtomComposer::pinch(from[0], to[0], from[1], to[1], duration(duration_ms)?),
            Composite::DrawPath {
                points,
                duration_ms,
            } => AtomComposer::draw_path(&points, duration_ms)?,
            Composite::PressKey { key } => AtomComposer::key_combo(&[key]),
            Composite::KeyCombo { keys } => {
                if keys.is_empty()
                    || keys.iter().collect::<std::collections::BTreeSet<_>>().len() != keys.len()
                {
                    return Err("expected distinct keys for key combo");
                }
                AtomComposer::key_combo(&keys)
            }
            Composite::ExecuteAtoms { atoms } => atoms
                .into_iter()
                .map(parse_atom)
                .collect::<Result<_, _>>()?,
        }
    };
    validate_atoms_batch(&atoms).map_err(|(_, msg)| msg)?;
    let scan = match (name, atoms.as_slice()) {
        ("scan_apps", [AtomOp::ScanApps { query }]) => Some(omni_cua_protocol::ScanRequest {
            include_installed_apps: true,
            app_query: query.clone(),
        }),
        ("scan_device", _) => Some(omni_cua_protocol::ScanRequest::default()),
        _ => None,
    };
    Ok(CommandPlan { atoms, scan })
}

const COMMAND_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

fn validate_execution(atoms: &[AtomOp]) -> Result<(), &'static str> {
    let mut state = omni_cua_action::ActiveState::new();
    let mut delay_ms = 0_u128;
    for atom in atoms {
        if let AtomOp::Sleep { ms } = atom {
            delay_ms += u128::from(*ms);
            if delay_ms >= COMMAND_TIMEOUT.as_millis() {
                return Err("scheduled waits must fit within the command timeout");
            }
        }
        let held = state.held_key_count() + state.held_pointer_count();
        state.record_executed(atom);
        if matches!(
            atom,
            AtomOp::KeyDown { .. }
                | AtomOp::KeyUp { .. }
                | AtomOp::PointerDown { .. }
                | AtomOp::PointerUp { .. }
        ) && held == state.held_key_count() + state.held_pointer_count()
        {
            return Err("duplicate down or unmatched up; use --emit for fragments");
        }
    }
    if !state.is_clean() {
        return Err("unreleased input; use --emit or pair down and up in one batch");
    }
    Ok(())
}

/// Submit a compiled batch to an explicitly selected Runtime. No tool argument can
/// supply a host or a session. Only the --emit form can leave a Down unpaired.
pub async fn submit(server: &str, session: &str, plan: CommandPlan) -> Result<Value, &'static str> {
    let CommandPlan { atoms, scan } = plan;
    validate_execution(&atoms)?;
    let mut url = reqwest::Url::parse(server).map_err(|_| "invalid server URL")?;
    if session.is_empty()
        || !session
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    {
        return Err("invalid session ID");
    }
    let local = matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
    if !(url.scheme() == "https" || (local && url.scheme() == "http"))
        || url.path() != "/"
        || url.query().is_some()
        || url.fragment().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err("use HTTPS or loopback HTTP with an origin URL");
    }
    let path = if scan.is_some() { "scan" } else { "atoms" };
    url.set_path(&format!("/v1/sessions/{session}/{path}"));
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .timeout(COMMAND_TIMEOUT)
        .build()
        .map_err(|_| "cannot initialize client")?;
    let request = client.post(url);
    let request = match &scan {
        Some(body) => request.json(body),
        None => request.json(&crate::NodeAtomsRequest {
            atoms: atoms.clone(),
        }),
    };
    let response = request
        .send()
        .await
        .map_err(|_| "runtime request failed; check device before retrying")?;
    match response.status().as_u16() {
        200 => {}
        409 => return Err("session busy or stopped"),
        404 => return Err("session or application not found"),
        _ => return Err("runtime rejected the command"),
    }
    if path == "scan" {
        let result: omni_cua_protocol::ScanResult =
            response.json().await.map_err(|_| "invalid scan response")?;
        return Ok(json!(result));
    }
    let result: crate::NodeAtomsResponse = response
        .json()
        .await
        .map_err(|_| "invalid execution response")?;
    if !crate::completion::valid_receipts(&atoms, &result.receipts) {
        return Err("incomplete or failed execution receipts");
    }
    Ok(json!(result))
}
