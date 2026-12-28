//! Frame decoded assistant content, never SSE delimiters or reasoning tokens.
use crate::{ModelEvent, ModelTransportError, tool_stream::Choice};
use tokio::sync::mpsc;

#[derive(Default)]
pub(super) struct Lines {
    response: Option<Option<String>>,
    partial: String,
    count: usize,
    stopped: bool,
    end_marker: bool,
}

fn invalid() -> ModelTransportError {
    ModelTransportError::StreamAborted("invalid or incomplete playbook stream".into())
}

impl Lines {
    pub(super) async fn accept(
        &mut self,
        id: Option<String>,
        choice: Choice,
        tx: &mpsc::Sender<ModelEvent>,
    ) -> Result<(), ModelTransportError> {
        if self.stopped
            || choice.index.unwrap_or(0) != 0
            || choice.message.is_some()
            || id
                .as_ref()
                .is_some_and(|s| s.trim().is_empty() || s.len() > 512)
            || self
                .response
                .as_ref()
                .is_some_and(|previous| previous != &id)
            || choice.finish_reason.as_deref().is_some_and(|r| r != "stop")
        {
            return Err(invalid());
        }
        self.response = Some(id);
        self.stopped = choice.finish_reason.is_some();
        let delta = choice.delta.ok_or_else(invalid)?;
        if delta.tool_calls.is_some()
            || delta.function_call.is_some()
            || delta
                .role
                .as_deref()
                .is_some_and(|role| role != "assistant")
        {
            return Err(invalid());
        }
        for piece in delta
            .content
            .as_deref()
            .unwrap_or_default()
            .split_inclusive('\n')
        {
            if self.partial.len() + piece.len() > 16_384 {
                return Err(invalid());
            }
            if let Some(line) = piece.strip_suffix('\n') {
                self.partial.push_str(line);
                if self.partial.ends_with('\r') {
                    self.partial.pop();
                }
                // Only classify complete records. Never trim a command or its arguments.
                if self.partial.trim_matches([' ', '\t']).is_empty() {
                    self.partial.clear();
                    continue;
                }
                if self.end_marker {
                    return Err(invalid());
                }
                if self.partial == "#end" {
                    self.partial.clear();
                    self.end_marker = true;
                    continue;
                }
                if self.count >= 256 {
                    return Err(invalid());
                }
                self.count += 1;
                // Commit before parsing the next record, even within one delta.
                // A bad suffix cannot retract a line already delivered to Runtime.
                let line = std::mem::take(&mut self.partial);
                if tx.send(ModelEvent::CommandLine(line)).await.is_err() {
                    break;
                }
            } else {
                self.partial.push_str(piece);
            }
        }
        Ok(())
    }

    pub(super) fn finish(&self) -> Result<Vec<ModelEvent>, ModelTransportError> {
        // A final marker makes models emit LF after the last command. EOF or
        // [DONE] can never turn an unterminated action into an executable record.
        if self.count > 0
            && (self.partial.is_empty() || (!self.end_marker && self.partial == "#end"))
        {
            Ok(Vec::new())
        } else if !self.end_marker
            && self.count < 256
            && !self.partial.is_empty()
            && self.partial != "#end"
        {
            // HTTP calls finish only after [DONE]. A broken stream, an invalid
            // suffix after #end or a record overflow must never invite a retry.
            Err(ModelTransportError::MissingPlaybookNewline)
        } else {
            Err(invalid())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};
    async fn push(
        lines: &mut Lines,
        id: &str,
        delta: Value,
    ) -> Result<Vec<ModelEvent>, ModelTransportError> {
        let choice = serde_json::from_value(json!({"index":0,"delta":delta})).unwrap();
        let (tx, mut rx) = mpsc::channel(256);
        lines.accept(Some(id.into()), choice, &tx).await?;
        drop(tx);
        let mut events = Vec::new();
        while let Some(event) = rx.recv().await {
            events.push(event);
        }
        Ok(events)
    }

    #[tokio::test]
    async fn playbook_commits_only_on_lf_at_every_character_split() {
        let body = "#type \"你好🌍\\n#look\"\r\n#press enter\n#end";
        for (index, _) in body.char_indices() {
            let mut lines = Lines::default();
            let (left, right) = body.split_at(index);
            let mut events = push(&mut lines, "a", json!({"content":left}))
                .await
                .unwrap();
            assert_eq!(events.len(), left.matches('\n').count());
            events.extend(
                push(&mut lines, "a", json!({"content":right}))
                    .await
                    .unwrap(),
            );
            assert!(lines.finish().is_ok());
            assert_eq!(
                events,
                vec![
                    ModelEvent::CommandLine("#type \"你好🌍\\n#look\"".into()),
                    ModelEvent::CommandLine("#press enter".into())
                ]
            );
        }
    }

    #[tokio::test]
    async fn playbook_skips_blank_records_without_spending_command_budget() {
        let mut lines = Lines::default();
        for piece in ["\n\n", " \t\r", "\n#type \"  \"\r"] {
            assert!(
                push(&mut lines, "a", json!({"content":piece}))
                    .await
                    .unwrap()
                    .is_empty()
            );
        }
        let delta = json!({"content":"\n\n#press enter\n#end\n\n"});
        assert_eq!(
            push(&mut lines, "a", delta).await.unwrap(),
            [
                ModelEvent::CommandLine("#type \"  \"".into()),
                ModelEvent::CommandLine("#press enter".into()),
            ]
        );
        assert!(lines.finish().is_ok());
        assert_eq!(lines.count, 2);
        assert!(
            push(&mut lines, "a", json!({"content":"\n#click 1 2\n"}))
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn playbook_blank_records_cannot_complete_an_empty_or_partial_turn() {
        for text in [
            "\n\r\n",
            " \t\n#end",
            "\n#press enter",
            "#look\n\n#press enter",
            "#look\n#end\n\n#end",
        ] {
            let mut lines = Lines::default();
            let events = push(&mut lines, "a", json!({"content":text}))
                .await
                .unwrap();
            assert_eq!(events.len(), usize::from(text.starts_with("#look")));
            assert!(lines.finish().is_err());
        }
        assert!(
            push(
                &mut Lines::default(),
                "a",
                json!({"content":" ".repeat(16_384) + "\n"})
            )
            .await
            .is_err()
        );
    }

    #[tokio::test]
    async fn playbook_rejects_ambiguous_or_unbounded_input() {
        for delta in [
            json!({"role":"user","content":"#look\n"}),
            json!({"tool_calls":[],"content":"#look\n"}),
            json!({"function_call":{},"content":"#look\n"}),
            json!({"content":"a".repeat(16_385)}),
            json!({"content":"#end\n#click 1 2\n"}),
        ] {
            assert!(push(&mut Lines::default(), "a", delta).await.is_err());
        }
        let mut lines = Lines::default();
        assert!(
            push(
                &mut lines,
                "a",
                json!({"reasoning_content":"#look\n","content":"#press enter"})
            )
            .await
            .unwrap()
            .is_empty()
        );
        assert!(
            push(&mut lines, "b", json!({"content":"\n"}))
                .await
                .is_err()
        );
        assert!(lines.finish().is_err());
    }
}
