//! Keep whole records, never unmatched tool calls. History can supply content,
//! but is deliberately absent from the set of current evidence IDs.
use omni_cua_model::{ContextConfig, ModelImage, ModelMessage, ModelTurnRequest};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Answer {
    pub task_id: String,
    pub instruction: String,
    pub summary: String,
    pub completed: bool,
}

impl Answer {
    pub fn range(&self, offset: usize, length: usize) -> Value {
        let count = self.summary.chars().count();
        if offset > count || !(1..=4096).contains(&length) {
            return json!({"error":"invalid history range"});
        }
        json!({"task_id":self.task_id,"offset":offset,"summary":self.summary.chars().skip(offset).take(length).collect::<String>(),
            "total_chars":count,"truncated": offset>0 || offset.saturating_add(length)<count,"historical":true})
    }
}

pub(crate) struct PlanningContext<'a> {
    pub required: Value,
    pub history: &'a [Answer],
    pub pairs: &'a [Value],
    pub images: Vec<(String, ModelImage)>,
}

impl PlanningContext<'_> {
    pub fn build(
        mut self,
        prefix: &str,
        config: ContextConfig,
    ) -> Result<ModelTurnRequest, &'static str> {
        let window = config.context_window.unwrap_or(128 * 1024) as usize;
        let reserve = 2048;
        let mut left =
            window.saturating_sub(reserve + prefix.len() + 128 + 1024 * self.images.len());
        if self.images.len() > config.max_context_images.unwrap_or(usize::MAX) {
            return Err("context_window: insufficient image slots");
        }
        let mut entries = vec![];
        let mut earlier = false;
        let base = self.required.to_string().len();
        left = left
            .checked_sub(base)
            .ok_or("context_window too small for required observations")?;
        let mut index_only = false;
        for (record,index) in self.pairs.iter().rev().map(|p|(p.clone(),None)).chain(
            self.history.iter().rev().map(|a|(json!(a),Some(json!({"task_id":a.task_id,"loaded":false,"summary_chars":a.summary.chars().count()}))))
        ){
            let size=record.to_string().len()+1;
            if !index_only && size<=left {
                entries.push(record);
                left-=size;
            }else{
                index_only=true;
                if let Some(index)=index && let Some(rest)=left.checked_sub(index.to_string().len()+1){
                    entries.push(index);
                    left=rest;
                }else{
                    earlier=true;
                }
            }
        }
        entries.reverse();
        self.required["records"] = Value::Array(entries);
        self.required["earlier_records_omitted"] = json!(earlier);
        let mut messages = vec![ModelMessage {
            role: "user".into(),
            content: self.required.to_string(),
            image: None,
        }];
        for (id, image) in self.images {
            messages.push(ModelMessage {
                role: "user".into(),
                content: id,
                image: Some(image),
            });
        }
        Ok(ModelTurnRequest {
            static_prefix_json: prefix.into(),
            messages,
            resized_width: 0,
            resized_height: 0,
        })
    }
}
