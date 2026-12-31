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
    ($name:ident, $cli:literal, $example:tt => $result:literal) => {
        Command {
            name: stringify!($name),
            cli: $cli,
            skill: "device",
            example: json!($example),
            kind: "observation",
            read_only: true,
            result: $result,
        }
    };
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
        builtin!(list_displays, "device displays", {} => "displays"),
        builtin!(get_foreground_app, "device foreground", {} => "foreground"),
        builtin!(locate_app_display, "device locate", {"app_id":"com.apple.calculator"} => "display_id"),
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
#[serde(deny_unknown_fields)]
struct Circle {
    center: (f64, f64),
    radius: f64,
    segments: u32,
}

#[derive(Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum PathArgs {
    Samples {
        points: Vec<Point>,
        duration_ms: u32,
    },
    Round {
        circle: Circle,
        viewport: (u32, u32),
        duration_ms: u32,
    },
}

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
    DrawPath(PathArgs),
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

pub(crate) const CONTROL_CHARACTER_KEY: &str =
    "control characters are not character keys; use named keys such as \"enter\"";

fn validate_key_controls(atoms: &[AtomOp]) -> Result<(), &'static str> {
    for atom in atoms {
        if let AtomOp::KeyDown { key } | AtomOp::KeyUp { key } = atom
            && matches!(key, KeyCode::Char(c) if c.is_control())
        {
            return Err(CONTROL_CHARACTER_KEY);
        }
    }
    Ok(())
}

fn duration(ms: u32) -> Result<u32, &'static str> {
    if !(10..=MAX_GESTURE_DURATION_MS).contains(&ms) || ms % 10 != 0 {
        return Err("gesture duration_ms must be a multiple of 10 in 10..=30000");
    }
    Ok(ms)
}

// The wire protocol accepts optional fields; this new command surface rejects misspellings.
fn parse_atom(value: &Value) -> Result<AtomOp, &'static str> {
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

#[derive(Serialize, Deserialize)]
#[serde(
    tag = "name",
    content = "args",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub(crate) enum Observation {
    ListDisplays {},
    GetForegroundApp {},
    LocateAppDisplay { app_id: String },
}

#[derive(Serialize)]
#[serde(untagged)]
pub(crate) enum Plan {
    Batch {
        atoms: Vec<AtomOp>,
        #[serde(skip)]
        scan: Option<omni_cua_protocol::ScanRequest>,
    },
    Observe(Observation),
}

#[derive(Serialize)]
pub struct CommandPlan(pub(crate) Plan);

impl std::fmt::Debug for CommandPlan {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CommandPlan").finish_non_exhaustive()
    }
}

const HINT_CLICK_COORDS: &str =
    "click.x and click.y must be numbers in [0,1] on the full screen, not pixels";
const HINT_PRESS_KEY: &str = "press_key.key must be a named key such as \"enter\", or {\"char\":\"a\"} for one printable character";

#[derive(Clone)]
pub(crate) struct CompileError {
    pub(crate) message: &'static str,
    pub(crate) hint: Option<String>,
    pub(crate) reason: &'static str,
}

impl CompileError {
    fn new(message: &'static str, reason: &'static str) -> Self {
        Self {
            message,
            hint: None,
            reason,
        }
    }

    fn with_hint(mut self, hint: impl Into<String>) -> Self {
        self.hint = Some(hint.into());
        self
    }
}

impl From<&'static str> for CompileError {
    fn from(message: &'static str) -> Self {
        let reason = match message {
            "invalid atom arguments"
            | "invalid atom"
            | "unknown atom field"
            | "invalid open target"
            | "invalid URL"
            | "expected an absolute HTTP or HTTPS URL" => "invalid_atom_arguments",
            CONTROL_CHARACTER_KEY => "invalid_key",
            _ => "invalid_arguments",
        };
        Self::new(message, reason)
    }
}

fn click_coords_invalid(args: &Value) -> bool {
    let Some(fields) = args.as_object() else {
        return false;
    };
    let valid = |key: &str| {
        fields
            .get(key)
            .and_then(Value::as_f64)
            .is_some_and(|value| value.is_finite() && (0.0..=1.0).contains(&value))
    };
    !(valid("x") && valid("y"))
}

fn press_key_field_invalid(args: &Value) -> bool {
    args.as_object()
        .is_some_and(|fields| fields.keys().all(|key| key == "key"))
}

fn standalone_tool(name: &str) -> Option<&'static str> {
    commands()
        .into_iter()
        .find(|command| command.name == name && command.kind == "composite")
        .map(|command| command.name)
}

pub fn compile(name: &str, args: Value) -> Result<CommandPlan, &'static str> {
    compile_detailed(name, args).map_err(|error| error.message)
}

pub(crate) fn compile_detailed(name: &str, mut args: Value) -> Result<CommandPlan, CompileError> {
    let obj = args.as_object_mut().ok_or("expected an argument object")?;
    if commands()
        .iter()
        .any(|c| c.name == name && c.kind == "observation")
    {
        let query = serde_json::from_value(json!({"name":name,"args":args}))
            .map_err(|_| "invalid device query")?;
        if let Observation::LocateAppDisplay { app_id } = &query {
            validate_app_id(app_id)?;
        }
        return Ok(CommandPlan(Plan::Observe(query)));
    }
    // Serde structs also accept positional arrays. This tool requires named fields.
    if name == "draw_path" && obj.get("circle").is_some_and(|v| !v.is_object()) {
        return Err("expected a circle object".into());
    }
    let atoms = if AtomOp::ALL_OP_NAMES.contains(&name) {
        if obj.insert("op".into(), json!(name)).is_some() {
            return Err("op is fixed by the command".into());
        }
        vec![parse_atom(&args)?]
    } else {
        let click_invalid = name == "click" && click_coords_invalid(&args);
        let key_invalid = name == "press_key" && press_key_field_invalid(&args);
        let command = serde_json::from_value(json!({"name":name,"args":args})).map_err(|_| {
            if click_invalid {
                CompileError::new(
                    "unknown command or invalid arguments",
                    "invalid_coordinates",
                )
                .with_hint(HINT_CLICK_COORDS)
            } else if key_invalid {
                CompileError::new("unknown command or invalid arguments", "invalid_key")
                    .with_hint(HINT_PRESS_KEY)
            } else {
                CompileError::from("unknown command or invalid arguments")
            }
        })?;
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
            Composite::DrawPath(PathArgs::Samples {
                points,
                duration_ms,
            }) => AtomComposer::draw_path(&points, duration_ms)?,
            Composite::DrawPath(PathArgs::Round {
                circle,
                viewport,
                duration_ms,
            }) => AtomComposer::circle(
                circle.center,
                circle.radius,
                viewport,
                circle.segments,
                duration_ms,
            )?,
            Composite::PressKey { key } => AtomComposer::key_combo(&[key]),
            Composite::KeyCombo { keys } => {
                if keys.is_empty()
                    || keys.iter().collect::<std::collections::BTreeSet<_>>().len() != keys.len()
                {
                    return Err("expected distinct keys for key combo".into());
                }
                AtomComposer::key_combo(&keys)
            }
            Composite::ExecuteAtoms { atoms } => {
                let mut compiled = Vec::with_capacity(atoms.len());
                for item in &atoms {
                    match parse_atom(item) {
                        Ok(atom) => compiled.push(atom),
                        Err(message) => {
                            if let Some(tool) = item
                                .get("op")
                                .and_then(Value::as_str)
                                .and_then(standalone_tool)
                            {
                                let hint = format!(
                                    "execute_atoms.atoms[].op allows only primitive atoms; {tool} is a standalone tool, not an item inside execute_atoms"
                                );
                                return Err(CompileError::new(message, "standalone_tool_in_atoms")
                                    .with_hint(hint));
                            }
                            return Err(message.into());
                        }
                    }
                }
                compiled
            }
        }
    };
    validate_key_controls(&atoms)?;
    validate_atoms_batch(&atoms).map_err(|(_, msg)| msg)?;
    let scan = match (name, atoms.as_slice()) {
        ("scan_apps", [AtomOp::ScanApps { query }]) => Some(omni_cua_protocol::ScanRequest {
            include_installed_apps: true,
            app_query: query.clone(),
        }),
        ("scan_device", _) => Some(omni_cua_protocol::ScanRequest::default()),
        _ => None,
    };
    Ok(CommandPlan(Plan::Batch { atoms, scan }))
}

pub(crate) fn validate_app_id(id: &str) -> Result<(), &'static str> {
    if id.trim().is_empty() || id.chars().any(char::is_control) {
        return Err("expected a nonempty application ID");
    }
    Ok(())
}

const COMMAND_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

pub(crate) fn validate_execution(atoms: &[AtomOp]) -> Result<(), &'static str> {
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
    let url = reqwest::Url::parse(server).map_err(|_| "invalid server URL")?;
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
    let endpoint = |path: &str| {
        let mut resource = url.clone();
        resource.set_path(&format!("/v1/sessions/{session}/{path}"));
        resource
    };
    let client = omni_cua_model::http_transport::webpki_client_builder()
        .map_err(|_| "cannot initialize client")?
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .timeout(COMMAND_TIMEOUT)
        .build()
        .map_err(|_| "cannot initialize client")?;
    let request = match &plan.0 {
        Plan::Observe(Observation::ListDisplays {}) => client.get(endpoint("displays")),
        Plan::Observe(Observation::GetForegroundApp {}) => client
            .post(endpoint("scan"))
            .json(&omni_cua_protocol::ScanRequest::default()),
        Plan::Observe(Observation::LocateAppDisplay { app_id }) => client
            .post(endpoint("locate-display"))
            .json(&crate::NodeLocateDisplayRequest {
                app_id: Some(app_id.clone()),
            }),
        Plan::Batch {
            scan: Some(body), ..
        } => client.post(endpoint("scan")).json(body),
        Plan::Batch { scan: None, atoms } => {
            validate_execution(atoms)?;
            client.post(endpoint("atoms")).json(&plan)
        }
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
    match plan.0 {
        Plan::Observe(Observation::ListDisplays {}) => {
            let data: crate::NodeDisplaysResponse =
                response.json().await.map_err(|_| "invalid display list")?;
            Ok(json!(data))
        }
        Plan::Observe(Observation::LocateAppDisplay { .. }) => {
            let data: crate::NodeLocateDisplayResponse = response
                .json()
                .await
                .map_err(|_| "invalid display location")?;
            Ok(json!({"display_id":data.display_id}))
        }
        Plan::Observe(Observation::GetForegroundApp {}) => {
            let data: omni_cua_protocol::ScanResult =
                response.json().await.map_err(|_| "invalid scan response")?;
            Ok(json!({"foreground":data.profile.foreground}))
        }
        Plan::Batch { scan: Some(_), .. } => {
            let result: omni_cua_protocol::ScanResult =
                response.json().await.map_err(|_| "invalid scan response")?;
            Ok(json!(result))
        }
        Plan::Batch { scan: None, atoms } => {
            let result: crate::NodeAtomsResponse = response
                .json()
                .await
                .map_err(|_| "invalid execution response")?;
            if !crate::completion::valid_receipts(&atoms, &result.receipts) {
                return Err("incomplete or failed execution receipts");
            }
            Ok(json!(result))
        }
    }
}

/// Decode once at the CLI/model boundary. Preserve serde_json's depth and
/// number limits, but reject duplicate keys even in nested atom objects.
pub fn arguments(raw: &str) -> Result<Value, &'static str> {
    serde_json::from_str::<UniqueValue>(raw)
        .map(|v| v.0)
        .map_err(|_| "invalid or ambiguous JSON arguments")
}

struct UniqueValue(Value);
impl<'de> Deserialize<'de> for UniqueValue {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        d.deserialize_any(UniqueVisitor).map(Self)
    }
}
struct UniqueVisitor;
impl<'de> serde::de::Visitor<'de> for UniqueVisitor {
    type Value = Value;
    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("JSON with unique keys")
    }
    fn visit_map<A: serde::de::MapAccess<'de>>(self, mut input: A) -> Result<Value, A::Error> {
        let mut obj = serde_json::Map::new();
        while let Some(key) = input.next_key::<String>()? {
            if obj.contains_key(&key) {
                return Err(serde::de::Error::custom("duplicate argument"));
            }
            obj.insert(key, input.next_value::<UniqueValue>()?.0);
        }
        Ok(Value::Object(obj))
    }
    fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut input: A) -> Result<Value, A::Error> {
        let mut items = Vec::new();
        while let Some(item) = input.next_element::<UniqueValue>()? {
            items.push(item.0);
        }
        Ok(Value::Array(items))
    }
    fn visit_unit<E>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }
    fn visit_bool<E>(self, v: bool) -> Result<Value, E> {
        Ok(v.into())
    }
    fn visit_str<E>(self, v: &str) -> Result<Value, E> {
        Ok(v.into())
    }
    fn visit_u64<E>(self, v: u64) -> Result<Value, E> {
        Ok(v.into())
    }
    fn visit_i64<E>(self, v: i64) -> Result<Value, E> {
        Ok(v.into())
    }
    fn visit_f64<E>(self, v: f64) -> Result<Value, E> {
        Ok(v.into())
    }
}
