use crate::{ModelEvent, ModelTransportError, model_coord_to_normalized};
use omni_cua_protocol::{AtomOp, CoordSpace};
use serde::Deserialize;

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum WireActionLine {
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

/// Incremental newline-delimited JSON parser converting streaming model text deltas
/// into normalized `ModelEvent`s as soon as each complete line arrives (`E2E-08`).
#[derive(Debug)]
pub(crate) struct ActionStreamParser {
    coord_space: CoordSpace,
    resized_width: u32,
    resized_height: u32,
    buffer: String,
    saw_done: bool,
}

impl ActionStreamParser {
    pub(crate) fn new(coord_space: CoordSpace, resized_width: u32, resized_height: u32) -> Self {
        Self {
            coord_space,
            resized_width,
            resized_height,
            buffer: String::new(),
            saw_done: false,
        }
    }

    pub(crate) fn push_delta(
        &mut self,
        delta: &str,
    ) -> Result<Vec<ModelEvent>, ModelTransportError> {
        self.buffer.push_str(delta);
        let mut events = Vec::new();
        while let Some(newline_idx) = self.buffer.find('\n') {
            let line = self.buffer[..newline_idx].to_string();
            self.buffer.drain(..=newline_idx);
            if let Some(ev) = self.parse_line(&line)? {
                events.push(ev);
            }
        }
        Ok(events)
    }

    pub(crate) fn finish(&mut self) -> Result<Vec<ModelEvent>, ModelTransportError> {
        let mut events = Vec::new();
        let remaining = std::mem::take(&mut self.buffer);
        if let Some(ev) = self.parse_line(&remaining)? {
            events.push(ev);
        }
        Ok(events)
    }

    pub(crate) fn saw_done(&self) -> bool {
        self.saw_done
    }

    fn parse_line(&mut self, raw_line: &str) -> Result<Option<ModelEvent>, ModelTransportError> {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() || trimmed.starts_with("```") {
            return Ok(None);
        }

        let parsed: WireActionLine = serde_json::from_str(trimmed).map_err(|err| {
            ModelTransportError::StreamAborted(format!("malformed action line from model: {err}"))
        })?;

        match parsed {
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
