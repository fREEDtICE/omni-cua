//! One allow-list for the tools advertised and accepted by a delegated role.
//! Device availability is checked before each request and again before use.
use super::{Agent, Failure, commands, json};
use crate::tool_schema::NAMED_KEYS;
use omni_cua_action::{composer::MAX_GESTURE_DURATION_MS, macos::keymap::keycode_to_macos};
use omni_cua_protocol::{AtomOp, KeyCode, TargetOs};
use serde::Deserialize;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Handler {
    Physical(&'static str),
    SetValue,
}

use Handler::{Physical, SetValue};

struct Tool {
    op: &'static str,
    handler: Handler,
    rule: &'static str,
}

const fn physical(op: &'static str, name: &'static str, rule: &'static str) -> Tool {
    Tool {
        op,
        handler: Physical(name),
        rule,
    }
}

const TOOLS: &[Tool] = &[
    physical(
        "vision.type",
        "text_input",
        "Insert the exact text string in the focused field.",
    ),
    physical(
        "vision.press",
        "press_key",
        "Press and release one key. For the Return key use \"enter\".",
    ),
    physical(
        "vision.key_combo",
        "key_combo",
        "Nonempty array of distinct keys, in press order.",
    ),
    physical(
        "vision.click",
        "click",
        "Click once at normalized x,y in [0,1].",
    ),
    physical(
        "vision.wheel",
        "wheel",
        "Signed 32-bit integer deltas at the pointer.",
    ),
    physical(
        "vision.pointer_move",
        "pointer_move",
        "Optional pointer_id integer 0..255, default 0.",
    ),
    physical(
        "vision.drag",
        "drag",
        "Drag between two [x,y] points. duration_ms: multiple of 10, at least 10.",
    ),
    physical(
        "vision.draw_path",
        "draw_path",
        "At least two points. duration_ms: 0 or at least one ms per segment. Provide points OR both circle {center:[x,y],radius,segments} and viewport [width,height] in positive integer pixels. Use 16..1024 segments, radius in (0,0.5] of shorter side, >=1 pixel, entirely on screen.",
    ),
    physical(
        "system.os_open",
        "os_open",
        "target requires kind and value strings. Open a verified app_id or use kind url for an absolute HTTP(S) URL. Nonblank value, no leading dash or control characters.",
    ),
    physical(
        "system.scan_apps",
        "scan_apps",
        "Read installed apps. Optional query string.",
    ),
    Tool {
        op: "ax.set_value",
        handler: SetValue,
        rule: "Set a string only on a unique enabled, writable, non-sensitive node from the current complete snapshot. Never infer identity by order.",
    },
];

fn visible(role: Agent) -> impl Iterator<Item = &'static Tool> {
    TOOLS.iter().filter(move |t| match t.handler {
        Physical(_) => role != Agent::Ax,
        SetValue => role != Agent::Vision,
    })
}

pub(super) fn resolve(role: Agent, op: &str) -> Result<Handler, Failure> {
    visible(role)
        .find(|t| t.op == op)
        .map(|t| t.handler)
        .ok_or("unsupported command")
}

pub(super) fn coordinate(atoms: &[AtomOp]) -> bool {
    atoms.iter().any(|a| {
        matches!(
            a,
            AtomOp::PointerMove { .. } | AtomOp::PointerDown { .. } | AtomOp::PointerUp { .. }
        )
    })
}

pub(super) fn moves_view(atoms: &[AtomOp]) -> bool {
    atoms
        .iter()
        .any(|a| matches!(a, AtomOp::Wheel { .. } | AtomOp::OsOpen { .. }))
}

// Use the target device, including for remote sessions on a different host OS.
pub(super) fn target(profile: &serde_json::Value) -> Result<TargetOs, Failure> {
    TargetOs::deserialize(&profile["os"]).map_err(|_| "missing target OS")
}

fn supported_key(os: TargetOs, key: &KeyCode) -> bool {
    os != TargetOs::Macos || keycode_to_macos(key).is_ok()
}

pub(super) fn check_target(os: TargetOs, atoms: &[AtomOp]) -> Result<(), Failure> {
    for atom in atoms {
        match atom {
            AtomOp::KeyDown { key } | AtomOp::KeyUp { key } if !supported_key(os, key) => {
                return Err("key unsupported on target device");
            }
            AtomOp::PointerMove { pointer_id, .. }
            | AtomOp::PointerDown { pointer_id, .. }
            | AtomOp::PointerUp { pointer_id, .. }
                if os == TargetOs::Macos && *pointer_id != 0 =>
            {
                return Err("desktop pointer_id must be 0");
            }
            _ => {}
        }
    }
    Ok(())
}

impl Tool {
    fn required(&self) -> serde_json::Value {
        match self.handler {
            SetValue => json!(["node_ref", "value"]),
            Physical(name) => crate::tool_schema::parameters(name)["required"].take(),
        }
    }
}

pub(super) fn ax_fields(command: &serde_json::Value) -> Result<(&str, &str), Failure> {
    let node = command["node_ref"].as_str().ok_or("missing node")?;
    let value = command["value"].as_str().ok_or("missing value")?;
    if command.as_object().is_none_or(|o| o.len() != 2) {
        return Err("ambiguous or read-only AX node");
    }
    Ok((node, value))
}

pub(super) fn safe_name(
    role: Agent,
    value: &serde_json::Value,
    control: Option<super::Control>,
) -> &str {
    let op = value["op"].as_str().unwrap_or_default();
    if control.is_some() || resolve(role, op).is_ok() {
        op
    } else {
        "unknown"
    }
}

// Only annotate a rejection from the existing command compiler or target check.
// These hints never participate in the decision to submit an action.
pub(super) fn diagnostic(role: Agent, v: &serde_json::Value, reason: Failure) -> super::Diagnostic {
    use super::Diagnostic;
    if reason == "unsupported command" {
        return Diagnostic::new(
            "unknown_tool",
            "op",
            "use an advertised operation for this role",
        );
    }
    let Some(tool) = visible(role).find(|t| v["op"] == t.op) else {
        return reason.into();
    };
    let required = tool.required();
    if let Some(field) = required
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|k| k.as_str())
        .find(|k| v.get(*k).is_none())
    {
        return Diagnostic::new("required", field, tool.rule);
    }
    let path = match (tool.handler, reason) {
        (_, "desktop pointer_id must be 0") => return Diagnostic::rule("pointer_id", reason),
        (Physical("press_key"), commands::CONTROL_CHARACTER_KEY) => {
            return Diagnostic::rule("key", reason);
        }
        (Physical("key_combo"), commands::CONTROL_CHARACTER_KEY) => {
            return Diagnostic::rule("keys", reason);
        }
        (Physical("key_combo"), "expected distinct keys for key combo") => "keys",
        (Physical("draw_path"), _) if v.get("points").is_none() && v.get("circle").is_none() => {
            return Diagnostic::new("required", "points", tool.rule);
        }
        (Physical("draw_path"), _) if v.get("circle").is_some() && v.get("viewport").is_none() => {
            return Diagnostic::new("required", "viewport", tool.rule);
        }
        (
            Physical("press_key"),
            "unknown command or invalid arguments" | "key unsupported on target device",
        ) => "key",
        (
            Physical("key_combo"),
            "unknown command or invalid arguments" | "key unsupported on target device",
        ) => "keys",
        (Physical("text_input"), "invalid atom arguments") => "text",
        (
            Physical("os_open"),
            "invalid URL" | "invalid open target" | "expected an absolute HTTP or HTTPS URL",
        ) => "target.value",
        (Physical("scan_apps"), "invalid atom arguments") => "query",
        (SetValue, "missing node") => "node_ref",
        (SetValue, "missing value") => "value",
        (_, reason) if reason.starts_with("gesture duration_ms") => "duration_ms",
        (
            _,
            "invalid atom arguments"
            | "unknown command or invalid arguments"
            | "unknown atom field",
        ) => "$",
        _ => return reason.into(),
    };
    Diagnostic::rule(path, tool.rule)
}

pub(super) fn instructions(role: Agent, os: TargetOs) -> Result<String, Failure> {
    let mut lines = vec![super::control::instructions(role),
        "Allowed tools with example arguments. Use exact names and types. Every example requires op. Required arguments are listed. Optional fields may be omitted. No extra fields. Use actual observed targets, never copy sample values.".into()];
    if role != Agent::Ax {
        lines.push(format!(
            "Key: exact lowercase name from {} or a single character object {{\"char\":\"a\"}}. Coordinates normalized to [0,1]. All duration_ms are integers <= {MAX_GESTURE_DURATION_MS}.",
            json!(NAMED_KEYS.iter().filter(|key| supported_key(os,key)).collect::<Vec<_>>())
        ));
        if os == TargetOs::Macos {
            lines.push(
                "Character keys require printable ASCII. For other text use vision.type.".into(),
            );
        }
    }
    let commands = commands::commands();
    for tool in visible(role) {
        let mut sample = match tool.handler {
            Physical(name) => commands
                .iter()
                .find(|c| c.name == name)
                .ok_or("unregistered managed command")?
                .example
                .clone(),
            SetValue => json!({"node_ref":"n1","value":"example"}),
        };
        sample["op"] = json!(tool.op);
        let rule = match (tool.handler, os) {
            (Physical("pointer_move"), TargetOs::Macos) => {
                "Optional pointer_id must be 0 (default 0)."
            }
            _ => tool.rule,
        };
        lines.push(format!(
            "{} required: {}. {rule}\n{sample}",
            tool.op,
            tool.required()
        ));
    }
    Ok(lines.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;
    use std::collections::BTreeSet;

    #[test]
    fn target_rules_match_native_key_mapping_and_preserve_mobile_commands() {
        let mobile = target(&json!({"os":"android"})).unwrap();
        let desktop = target(&json!({"os":"macos"})).unwrap();
        let phone = instructions(Agent::Vision, mobile).unwrap();
        let mac = instructions(Agent::Vision, desktop).unwrap();
        assert!(phone.contains("0..255") && !mac.contains("0..255"));
        for key in NAMED_KEYS {
            let encoded = json!(key).to_string();
            let supported = keycode_to_macos(key).is_ok();
            assert!(phone.contains(&encoded));
            assert_eq!(mac.contains(&encoded), supported);
            for atom in [
                AtomOp::KeyDown { key: key.clone() },
                AtomOp::KeyUp { key: key.clone() },
            ] {
                let atoms = std::slice::from_ref(&atom);
                assert!(check_target(mobile, atoms).is_ok());
                assert_eq!(check_target(desktop, atoms).is_ok(), supported);
            }
        }
        for id in [0, 1, 255] {
            let atoms = [AtomOp::PointerMove {
                x: 0.5,
                y: 0.5,
                pointer_id: id,
            }];
            assert!(check_target(mobile, &atoms).is_ok());
            assert_eq!(check_target(desktop, &atoms).is_ok(), id == 0);
        }
        assert!(check_target(desktop, &[AtomOp::TextInput { text: "文".into() }]).is_ok());
    }

    #[test]
    fn advertised_examples_are_unique_and_route_to_valid_commands() {
        for (role, count) in [(Agent::Vision, 10), (Agent::Ax, 1), (Agent::Hybrid, 11)] {
            let prompt = instructions(role, TargetOs::Macos).unwrap();
            let mut ops = BTreeSet::new();
            for line in prompt.lines().filter(|line| line.starts_with('{')) {
                let mut args: Value = serde_json::from_str(line).unwrap();
                let op = args.as_object_mut().unwrap().remove("op").unwrap();
                let name = op.as_str().unwrap();
                assert!(ops.insert(name.to_owned()));
                match resolve(role, name).unwrap() {
                    Physical(target) => {
                        let commands::Plan::Batch { atoms, .. } =
                            commands::compile(target, args).unwrap().0
                        else {
                            panic!("unexpected observation {name}");
                        };
                        commands::validate_execution(&atoms).unwrap();
                        check_target(TargetOs::Macos, &atoms).unwrap();
                    }
                    SetValue => {
                        assert_eq!(name, "ax.set_value");
                        assert!(args["node_ref"].is_string() && args["value"].is_string());
                    }
                }
            }
            assert_eq!(ops.len(), count);
            for t in TOOLS {
                assert_eq!(ops.contains(t.op), resolve(role, t.op).is_ok());
            }
            for forbidden in [
                "press",
                "keyboard.press",
                "vision.execute_atoms",
                "system.clipboard_get",
                "vision.ax.set_value",
            ] {
                assert!(resolve(role, forbidden).is_err());
            }
        }
    }

    #[test]
    fn named_key_examples_and_gesture_boundaries_match_the_compiler() {
        for key in NAMED_KEYS {
            commands::compile("press_key", json!({"key":key})).unwrap();
            commands::compile("key_combo", json!({"keys":[key,{"char":"A"}]})).unwrap();
        }
        for (ms, ok) in [
            (0, false),
            (9, false),
            (10, true),
            (11, false),
            (30_000, true),
            (30_001, false),
        ] {
            assert_eq!(
                commands::compile("drag", json!({"from":[0,0],"to":[1,1],"duration_ms":ms}))
                    .is_ok(),
                ok
            );
        }
        for (name, args) in [
            ("pointer_move", json!({"x":1.1,"y":0})),
            ("pointer_move", json!({"x":0,"y":0,"pointer_id":256})),
            ("click", json!({"x":-0.1,"y":0})),
            ("wheel", json!({"dx":1.5,"dy":0})),
            ("text_input", json!({"text":"a","extra":null})),
            ("press_key", json!({})),
            ("press_key", json!({"key":{"char":"ab"}})),
            ("key_combo", json!({"keys":[]})),
            ("key_combo", json!({"keys":["shift",1]})),
            ("draw_path", json!({"points":[[0,0]],"duration_ms":0})),
            (
                "draw_path",
                json!({"points":[[0,0],[1,0],[0,1]],"duration_ms":1}),
            ),
            (
                "os_open",
                json!({"target":{"kind":"url","value":"file:///tmp"}}),
            ),
            ("scan_apps", json!({"query":true})),
        ] {
            assert!(commands::compile(name, args).is_err(), "{name}");
        }
    }

    #[test]
    fn only_pointer_positioning_commands_require_a_fresh_frame() {
        for (name, args) in [
            ("click", json!({"x":0.5,"y":0.5})),
            (
                "drag",
                json!({"from":[0.2,0.5],"to":[0.8,0.5],"duration_ms":10}),
            ),
            ("pointer_move", json!({"x":0.5,"y":0.5})),
            (
                "draw_path",
                json!({"points":[[0.2,0.4],[0.3,0.5]],"duration_ms":0}),
            ),
        ] {
            let commands::Plan::Batch { atoms, .. } = commands::compile(name, args).unwrap().0
            else {
                panic!("unexpected observation {name}");
            };
            assert!(coordinate(&atoms), "{name}");
            assert!(!moves_view(&atoms), "{name}");
        }
        for (name, args) in [
            ("text_input", json!({"text":"hello"})),
            ("press_key", json!({"key":"enter"})),
            ("key_combo", json!({"keys":["primary",{"char":"a"}]})),
        ] {
            let commands::Plan::Batch { atoms, .. } = commands::compile(name, args).unwrap().0
            else {
                panic!("unexpected observation {name}");
            };
            assert!(!coordinate(&atoms), "{name}");
            assert!(!moves_view(&atoms), "{name}");
        }
        for (name, args) in [
            ("wheel", json!({"dx":0,"dy":-5})),
            (
                "os_open",
                json!({"target":{"kind":"app_id","value":"com.apple.Safari"}}),
            ),
        ] {
            let commands::Plan::Batch { atoms, .. } = commands::compile(name, args).unwrap().0
            else {
                panic!("unexpected observation {name}");
            };
            assert!(!coordinate(&atoms), "{name}");
            assert!(moves_view(&atoms), "{name}");
        }
    }
}
