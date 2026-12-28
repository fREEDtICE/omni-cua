use crate::{ModelEvent, ModelTransportError, model_coord_to_normalized};
use omni_cua_protocol::{AtomOp, CoordSpace};
use serde::Deserialize;

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum WireActionLine {
    Stagnated {
        stagnated: String,
    },
    Done {
        done: bool,
        #[serde(default)]
        summary: Option<String>,
    },
    Batch {
        atoms: Vec<AtomOp>,
        #[serde(default)]
        raw_macro: Option<String>,
    },
    Single(AtomOp),
}

/// Incremental JSON-object stream parser converting streaming model text deltas into normalized
/// `ModelEvent`s as soon as each complete `{...}` arrives (`E2E-08`), while tolerating real-VLM
/// pretty-printed multi-line JSON, markdown code fences, brief prose, and `<think>...</think>` blocks.
#[derive(Debug)]
pub(crate) struct ActionStreamParser {
    coord_space: CoordSpace,
    resized_width: u32,
    resized_height: u32,
    outside_tail: String,
    in_think: bool,
    obj_buf: String,
    brace_depth: usize,
    in_string: bool,
    escaped: bool,
    saw_done: bool,
}

impl ActionStreamParser {
    pub(crate) fn new(coord_space: CoordSpace, resized_width: u32, resized_height: u32) -> Self {
        Self {
            coord_space,
            resized_width,
            resized_height,
            outside_tail: String::new(),
            in_think: false,
            obj_buf: String::new(),
            brace_depth: 0,
            in_string: false,
            escaped: false,
            saw_done: false,
        }
    }

    pub(crate) fn push_delta(
        &mut self,
        delta: &str,
    ) -> Result<Vec<ModelEvent>, ModelTransportError> {
        let mut events = Vec::new();
        for ch in delta.chars() {
            if self.brace_depth > 0 {
                self.push_inside_object(ch, &mut events)?;
            } else if self.in_think {
                self.push_outside_tail(ch);
                if self.outside_tail.ends_with("</think>") {
                    self.in_think = false;
                    self.outside_tail.clear();
                }
            } else if ch == '{' {
                self.outside_tail.clear();
                self.obj_buf.clear();
                self.obj_buf.push('{');
                self.brace_depth = 1;
                self.in_string = false;
                self.escaped = false;
            } else {
                self.push_outside_tail(ch);
                if self.outside_tail.ends_with("<think>") {
                    self.in_think = true;
                    self.outside_tail.clear();
                }
            }
        }
        Ok(events)
    }

    pub(crate) fn finish(&mut self) -> Result<Vec<ModelEvent>, ModelTransportError> {
        if self.brace_depth > 0 {
            self.obj_buf.clear();
            self.brace_depth = 0;
            return Err(ModelTransportError::StreamAborted(
                "malformed action line from model: unterminated JSON object".to_string(),
            ));
        }
        Ok(Vec::new())
    }

    pub(crate) fn saw_done(&self) -> bool {
        self.saw_done
    }

    fn push_outside_tail(&mut self, ch: char) {
        self.outside_tail.push(ch);
        if self.outside_tail.len() > 32 {
            let mut boundary = self.outside_tail.len() - 16;
            while !self.outside_tail.is_char_boundary(boundary) {
                boundary += 1;
            }
            self.outside_tail.drain(..boundary);
        }
    }

    fn push_inside_object(
        &mut self,
        ch: char,
        events: &mut Vec<ModelEvent>,
    ) -> Result<(), ModelTransportError> {
        self.obj_buf.push(ch);
        if self.in_string {
            if self.escaped {
                self.escaped = false;
            } else if ch == '\\' {
                self.escaped = true;
            } else if ch == '"' {
                self.in_string = false;
            }
            return Ok(());
        }
        match ch {
            '"' => self.in_string = true,
            '{' => self.brace_depth = self.brace_depth.saturating_add(1),
            '}' => {
                self.brace_depth = self.brace_depth.saturating_sub(1);
                if self.brace_depth == 0 {
                    let raw = std::mem::take(&mut self.obj_buf);
                    if let Some(ev) = self.parse_object(&raw)? {
                        events.push(ev);
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn parse_object(&mut self, raw_obj: &str) -> Result<Option<ModelEvent>, ModelTransportError> {
        let malformed = |err: serde_json::Error| {
            ModelTransportError::StreamAborted(format!("malformed action line from model: {err}"))
        };
        let value: serde_json::Value = serde_json::from_str(raw_obj).map_err(malformed)?;
        // Untagged variants otherwise silently discard conflicting top-level fields.
        if ["op", "atoms", "done", "stagnated"]
            .iter()
            .filter(|key| value.get(**key).is_some())
            .count()
            != 1
        {
            return Err(ModelTransportError::StreamAborted(
                "malformed action line: expected exactly one action or decision".into(),
            ));
        }
        // Decode the original object so serde can reject duplicate fields, including
        // inside atoms. A Value would silently retain only the last occurrence.
        let parsed: WireActionLine = serde_json::from_str(raw_obj).map_err(malformed)?;

        match parsed {
            WireActionLine::Stagnated { stagnated } => {
                if stagnated.trim().is_empty() {
                    return Err(ModelTransportError::StreamAborted(
                        "missing stagnation reason".into(),
                    ));
                }
                self.saw_done = true;
                Ok(Some(ModelEvent::Stagnated { reason: stagnated }))
            }
            WireActionLine::Done {
                done: true,
                summary,
            } => {
                self.saw_done = true;
                Ok(Some(ModelEvent::Done { summary }))
            }
            WireActionLine::Done { done: false, .. } => Ok(None),
            WireActionLine::Batch { atoms, raw_macro } => {
                if atoms.is_empty() {
                    return Err(ModelTransportError::StreamAborted(
                        "model emitted empty action batch".to_string(),
                    ));
                }
                let normalized = self.normalize_atoms(atoms)?;
                Ok(Some(ModelEvent::ActionBatch {
                    atoms: normalized,
                    raw_macro,
                }))
            }
            WireActionLine::Single(op) => {
                let normalized = self.normalize_atoms(vec![op])?;
                Ok(Some(ModelEvent::ActionBatch {
                    atoms: normalized,
                    raw_macro: None,
                }))
            }
        }
    }

    fn normalize_atoms(&self, atoms: Vec<AtomOp>) -> Result<Vec<AtomOp>, ModelTransportError> {
        let mut out = Vec::with_capacity(atoms.len());
        for atom in atoms {
            let normalized = match atom {
                AtomOp::PointerMove { x, y, pointer_id } => {
                    let (nx, ny) = model_coord_to_normalized(
                        x,
                        y,
                        self.coord_space,
                        self.resized_width,
                        self.resized_height,
                    )?;
                    AtomOp::PointerMove {
                        x: nx.get(),
                        y: ny.get(),
                        pointer_id,
                    }
                }
                other => other,
            };
            out.push(normalized);
        }
        Ok(out)
    }
}
