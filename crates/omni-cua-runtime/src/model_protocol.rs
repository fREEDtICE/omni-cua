//! Private wire contracts shared by managed roles. No task state or device authority.
use serde::{Serialize, de::DeserializeOwned};
use serde_json::Value;
use serde_path_to_error::Segment;

pub(crate) const VERSION: &str = "managed/2b";

#[derive(Debug, Serialize)]
pub(crate) struct Diagnostic {
    pub stage: &'static str,
    pub code: &'static str,
    pub field: String,
    pub expected: &'static str,
}

impl Diagnostic {
    pub fn new(code: &'static str, field: impl Into<String>, expected: &'static str) -> Self {
        Self {
            stage: "decode",
            code,
            field: field.into(),
            expected,
        }
    }

    pub fn rule(field: impl Into<String>, expected: &'static str) -> Self {
        Self {
            stage: "validation",
            ..Self::new("invalid_value", field, expected)
        }
    }

    pub fn message(&self) -> String {
        if self.stage == "runtime" {
            self.expected.into()
        } else {
            format!("{} {}: {}", self.code, self.field, self.expected)
        }
    }
}

impl From<&'static str> for Diagnostic {
    fn from(reason: &'static str) -> Self {
        Self {
            stage: "runtime",
            code: "runtime_condition",
            field: "$".into(),
            expected: reason,
        }
    }
}

pub(crate) fn object(text: &str) -> Result<Value, Diagnostic> {
    omni_cua_model::managed::object(text).map_err(|e| Diagnostic::new("invalid_object", "$", e))
}

// Never include a serde error, model-provided unknown key, or value in feedback.
// Only paths traversed by typed struct fields and array indices are meaningful.
pub(crate) fn typed<T: DeserializeOwned>(
    value: Value,
    at: &str,
    rule: &'static str,
) -> Result<T, Diagnostic> {
    serde_path_to_error::deserialize(value).map_err(|err| {
        let mut path = at.to_owned();
        for part in err.path() {
            match part {
                Segment::Seq { index } => path.push_str(&format!("[{index}]")),
                Segment::Map { key } if known(key) => append(&mut path, key),
                _ => break,
            }
        }
        let error = err.inner().to_string();
        let mut code = "invalid_type";
        if let Some(name) = error
            .strip_prefix("missing field `")
            .and_then(|s| s.strip_suffix('`'))
            .filter(|s| known(s))
        {
            append(&mut path, name);
            code = "required";
        } else if let Some(name) = error
            .strip_prefix("invalid tagged field `")
            .and_then(|s| s.strip_suffix('`'))
            .filter(|s| known(s))
        {
            append(&mut path, name);
        } else if error.starts_with("unknown field `") {
            code = "unknown_field";
        } else if error.starts_with("unknown variant `") {
            code = "invalid_enum";
        }
        if path.is_empty() {
            path.push('$');
        }
        Diagnostic::new(code, path, rule)
    })
}

// Internally tagged enums buffer their payload. Track fields inside that
// buffer without reinterpreting the original map or positional sequence.
pub(crate) fn tagged_fields<'de, D, T>(input: D) -> Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::Deserialize<'de>,
{
    serde_path_to_error::deserialize(input).map_err(|err| match err.path().iter().next() {
        Some(Segment::Map { key }) if known(key) => {
            serde::de::Error::custom(format!("invalid tagged field `{key}`"))
        }
        _ => err.into_inner(),
    })
}

fn append(path: &mut String, key: &str) {
    if !path.is_empty() {
        path.push('.');
    }
    path.push_str(key)
}

fn known(key: &str) -> bool {
    matches!(
        key,
        "progress"
            | "criteria"
            | "criteria_updates"
            | "tool"
            | "arguments"
            | "id"
            | "op"
            | "description"
            | "status"
            | "evidence_refs"
            | "operation_id"
            | "state"
            | "queries"
            | "agent"
            | "objective"
            | "success_criteria"
            | "constraints"
            | "context"
            | "irreversible"
            | "effects"
            | "limits"
            | "timeout_ms"
            | "summary"
            | "reason"
            | "type"
            | "scope"
            | "role"
            | "name"
            | "task_id"
            | "offset"
            | "length"
    )
}

#[derive(Clone, Copy)]
pub(crate) struct Fields {
    pub required: &'static [&'static str],
    pub conditional: &'static [&'static str],
    pub optional: &'static [&'static str],
}

impl Fields {
    pub fn describe(self) -> String {
        let mut groups = vec![format!("required: {}", self.required.join(", "))];
        if !self.conditional.is_empty() {
            groups.push(format!("conditional: {}", self.conditional.join(", ")));
        }
        if !self.optional.is_empty() {
            groups.push(format!("optional: {}", self.optional.join(", ")));
        }
        format!("{}.", groups.join("; "))
    }
}

// The same declaration drives serde missing-field handling and the model's field list.
macro_rules! wire {
    ($(#[$attr:meta])* $vis:vis struct $name:ident {
        required { $($req:ident : $ty:ty),* $(,)? }
        $(conditional { $($cond:ident : $cty:ty),* $(,)? })?
        optional { $($(#[$optattr:meta])* $opt:ident : $oty:ty),* $(,)? }
    }) => {
        $(#[$attr])*
        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        $vis struct $name {
            $(pub $req: $ty,)*
            $($(pub $cond: $cty,)*)?
            $(#[serde(default)] $(#[$optattr])* pub $opt: $oty,)*
        }
        impl $name {
            const FIELDS: $crate::model_protocol::Fields = $crate::model_protocol::Fields {
                required: &[$(stringify!($req)),*],
                conditional: &[$($(stringify!($cond)),*)?],
                optional: &[$(stringify!($opt)),*],
            };
        }
    }
}
pub(crate) use wire;
