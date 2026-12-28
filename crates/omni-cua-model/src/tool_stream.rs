//! Native OpenAI-compatible calls. Only a choice finish seals its arguments.
use crate::{ActionFormat, ModelEvent, ModelTransportError};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: String,
}

#[derive(Deserialize, Default)]
pub(super) struct Delta {
    pub role: Option<String>,
    pub function_call: Option<serde::de::IgnoredAny>,
    pub content: Option<String>,
    pub tool_calls: Option<Vec<Fragment>>,
    pub reasoning_content: Option<String>,
}

#[derive(Deserialize)]
pub(super) struct Choice {
    pub index: Option<usize>,
    pub delta: Option<Delta>,
    pub message: Option<Delta>,
    pub finish_reason: Option<String>,
}

#[derive(Deserialize)]
pub(super) struct Fragment {
    index: Option<usize>,
    id: Option<String>,
    #[serde(rename = "type")]
    kind: Option<String>,
    function: Option<Function>,
}
#[derive(Deserialize)]
struct Function {
    name: Option<String>,
    arguments: Option<String>,
}

#[derive(Default)]
pub(super) struct Calls {
    response: Option<Option<String>>,
    parts: BTreeMap<usize, ToolCall>,
    sealed: bool,
    bytes: usize,
    reasoning: String,
    content: String,
}

fn invalid() -> ModelTransportError {
    ModelTransportError::StreamAborted("incomplete or ambiguous tool response".into())
}

impl Calls {
    pub fn accept(
        &mut self,
        mut choice: Choice,
        stream: bool,
    ) -> Result<Vec<ModelEvent>, ModelTransportError> {
        if self.sealed
            || choice.index.unwrap_or(0) != 0
            || stream && choice.index.is_none()
            || choice.delta.is_some() && choice.message.is_some()
        {
            return Err(invalid());
        }
        let piece = if stream {
            choice.delta.take()
        } else {
            choice.message.take()
        }
        .ok_or_else(invalid)?;
        for (target, part) in [
            (&mut self.reasoning, piece.reasoning_content),
            (&mut self.content, piece.content),
        ] {
            if let Some(value) = part {
                self.bytes = self.bytes.saturating_add(value.len());
                target.push_str(&value);
            }
        }
        let mut seen = BTreeSet::new();
        for (pos, f) in piece.tool_calls.unwrap_or_default().into_iter().enumerate() {
            let index = if stream {
                f.index.ok_or_else(invalid)?
            } else {
                if f.index.is_some_and(|i| i != pos) {
                    return Err(invalid());
                }
                pos
            };
            if !seen.insert(index)
                || index >= 16
                || f.kind.as_deref().is_some_and(|s| s != "function")
            {
                return Err(invalid());
            }
            let entry = self.parts.entry(index).or_default();
            if let Some(id) = f.id.filter(|s| !s.is_empty()) {
                if !entry.id.is_empty()
                    || f.kind.is_none()
                    || id.len() > 256
                    || id.trim() != id
                    || id.chars().any(char::is_control)
                {
                    return Err(invalid());
                }
                entry.id = id;
            }
            if entry.id.is_empty() {
                return Err(invalid());
            }
            if let Some(function) = f.function {
                if let Some(name) = function.name.filter(|s| !s.is_empty()) {
                    if !entry.name.is_empty()
                        || name.len() > 64
                        || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
                    {
                        return Err(invalid());
                    }
                    entry.name = name;
                }
                if let Some(args) = function.arguments {
                    self.bytes = self.bytes.saturating_add(args.len());
                    entry.arguments.push_str(&args);
                }
            }
        }
        if self.bytes > 1_048_576 {
            return Err(invalid());
        }
        let Some(reason) = choice.finish_reason else {
            return Ok(Vec::new());
        };
        if reason != "tool_calls" || self.parts.is_empty() {
            return Err(invalid());
        }
        let mut ids = BTreeSet::new();
        for (i, (&index, call)) in self.parts.iter().enumerate() {
            if i != index || call.name.is_empty() || !ids.insert(&call.id) {
                return Err(invalid());
            }
        }
        self.sealed = true;
        Ok(vec![ModelEvent::ToolCalls {
            calls: std::mem::take(&mut self.parts).into_values().collect(),
            content: std::mem::take(&mut self.content),
            reasoning: std::mem::take(&mut self.reasoning),
        }])
    }
    pub fn finish(&self) -> Result<Vec<ModelEvent>, ModelTransportError> {
        if self.sealed {
            Ok(Vec::new())
        } else {
            Err(invalid())
        }
    }
}

#[derive(Default)]
pub(super) struct Assistant {
    id: Option<Option<String>>,
    sealed: bool,
    bytes: usize,
}

impl Assistant {
    fn accept(
        &mut self,
        id: Option<String>,
        choice: Choice,
        stream: bool,
    ) -> Result<Vec<ModelEvent>, ModelTransportError> {
        if self.sealed
            || choice.index.unwrap_or(0) != 0
            || self.id.as_ref().is_some_and(|seen| seen != &id)
            || choice.finish_reason.as_deref().is_some_and(|r| r != "stop")
            || choice.delta.is_some() == choice.message.is_some()
        {
            return Err(invalid());
        }
        self.id = Some(id);
        self.sealed = choice.finish_reason.is_some();
        let piece = if stream { choice.delta } else { choice.message }.ok_or_else(invalid)?;
        if piece.tool_calls.is_some()
            || piece.function_call.is_some()
            || piece.role.as_deref().is_some_and(|r| r != "assistant")
        {
            return Err(invalid());
        }
        let text = piece.content.unwrap_or_default();
        self.bytes = self.bytes.saturating_add(text.len());
        if self.bytes > 256 * 1024 {
            return Err(invalid());
        }
        Ok(vec![ModelEvent::AssistantDelta(text)])
    }
}

pub(super) enum Decision {
    Assistant(Assistant),
    Text(crate::action_parser::ActionStreamParser),
    Native(Calls),
    Playbook(crate::command_stream::Lines),
}

impl Decision {
    pub fn new(
        config: &omni_cua_protocol::ModelConfig,
        request: &crate::ModelTurnRequest,
        format: ActionFormat,
    ) -> Self {
        match format {
            ActionFormat::Native => Self::Native(Calls::default()),
            ActionFormat::Playbook => Self::Playbook(Default::default()),
            ActionFormat::Json => Self::Text(crate::action_parser::ActionStreamParser::new(
                config.coord_space,
                request.resized_width,
                request.resized_height,
            )),
        }
    }
    pub async fn consume(
        &mut self,
        id: Option<String>,
        mut choices: Vec<Choice>,
        stream: bool,
        failed: bool,
        tx: &tokio::sync::mpsc::Sender<ModelEvent>,
    ) -> Result<(), ModelTransportError> {
        if failed || choices.len() > 1 {
            return Err(invalid());
        }
        let Some(choice) = choices.pop() else {
            return Ok(());
        };
        let events = match self {
            Self::Assistant(text) => text.accept(id, choice, stream),
            Self::Playbook(lines) => return lines.accept(id, choice, tx).await,
            Self::Native(c) => {
                if id
                    .as_ref()
                    .is_some_and(|s| s.trim().is_empty() || s.len() > 512)
                    || c.response.as_ref().is_some_and(|first| first != &id)
                {
                    return Err(invalid());
                }
                c.response = Some(id);
                c.accept(choice, stream)
            }
            Self::Text(t) => {
                let piece = if stream { choice.delta } else { choice.message }.unwrap_or_default();
                if piece.tool_calls.is_some() {
                    return Err(invalid());
                }
                t.push_delta(piece.content.as_deref().unwrap_or_default())
            }
        }?;
        for event in events {
            if tx.send(event).await.is_err() {
                break;
            }
        }
        Ok(())
    }
    pub fn saw_done(&self) -> bool {
        matches!(self,Self::Text(t) if t.saw_done())
    }
    pub fn finish(&mut self) -> Result<Vec<ModelEvent>, ModelTransportError> {
        match self {
            Self::Assistant(text) if text.sealed => Ok(Vec::new()),
            Self::Assistant(_) => Err(invalid()),
            Self::Playbook(lines) => lines.finish(),
            Self::Native(c) => c.finish(),
            Self::Text(t) => t.finish(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};
    fn push(
        p: &mut Calls,
        fragments: Vec<Value>,
        finish: Option<&str>,
    ) -> Result<Vec<ModelEvent>, ModelTransportError> {
        let data = json!({"index":0,"delta":{"tool_calls":fragments},"finish_reason":finish});
        p.accept(serde_json::from_value(data).unwrap(), true)
    }
    fn part(index: usize, id: &str) -> Value {
        json!({"index":index,"id":id,"type":"function","function":{"name":"read_skill","arguments":"{\"name\":\"poi"}})
    }
    #[test]
    fn interleaved_calls_bind_by_index_and_wait_for_finish() {
        let mut p = Calls::default();
        assert!(
            push(&mut p, vec![part(1, "b"), part(0, "a")], None)
                .unwrap()
                .is_empty()
        );
        let tail = json!({"index":0,"function":{"arguments":"nter\"}"}});
        assert!(push(&mut p, vec![tail], None).unwrap().is_empty());
        assert!(p.finish().is_err());
        let tail = json!({"index":1,"function":{"arguments":"nt\"}"}});
        let sealed = push(&mut p, vec![tail], Some("tool_calls")).unwrap();
        assert!(
            matches!(sealed.as_slice(),[ModelEvent::ToolCalls{calls,..}] if calls[0].id=="a" && calls[0].arguments=="{\"name\":\"pointer\"}" && calls[1].id=="b")
        );
        assert!(push(&mut p, vec![], Some("tool_calls")).is_err());
    }
    #[test]
    fn reject_duplicate_and_inconsistent_tool_ids() {
        for parts in [
            vec![part(0, "a"), part(0, "b")],
            vec![part(0, "a"), part(1, "a")],
            vec![part(1, "a")],
        ] {
            let mut p = Calls::default();
            assert!(push(&mut p, parts, Some("tool_calls")).is_err());
        }
    }
}
