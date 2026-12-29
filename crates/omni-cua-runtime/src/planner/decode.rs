//! Reject duplicate keys before serde_json::Value can discard the first
//! occurrence. Tool arguments, including nested objects, share this boundary.
use serde::de::{self, Deserialize, MapAccess, SeqAccess, Visitor};
use serde_json::Value;
use std::{collections::BTreeSet, fmt};

struct Unique;
impl<'de> Deserialize<'de> for Unique {
    fn deserialize<D: de::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(Unique)
    }
}
impl<'de> Visitor<'de> for Unique {
    type Value = Self;
    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("unambiguous JSON")
    }
    fn visit_unit<E>(self) -> Result<Self, E> {
        Ok(self)
    }
    fn visit_bool<E>(self, _: bool) -> Result<Self, E> {
        Ok(self)
    }
    fn visit_i64<E>(self, _: i64) -> Result<Self, E> {
        Ok(self)
    }
    fn visit_u64<E>(self, _: u64) -> Result<Self, E> {
        Ok(self)
    }
    fn visit_f64<E>(self, _: f64) -> Result<Self, E> {
        Ok(self)
    }
    fn visit_str<E>(self, _: &str) -> Result<Self, E> {
        Ok(self)
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self, A::Error> {
        while seq.next_element::<Unique>()?.is_some() {}
        Ok(self)
    }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self, A::Error> {
        let mut keys = BTreeSet::new();
        while let Some(key) = map.next_key::<String>()? {
            if !keys.insert(key) {
                return Err(de::Error::custom("duplicate field"));
            }
            map.next_value::<Unique>()?;
        }
        Ok(self)
    }
}

pub(crate) fn object(text: &str) -> Result<Value, &'static str> {
    serde_json::from_str::<Unique>(text).map_err(|_| "invalid JSON or duplicate field")?;
    let value: Value = serde_json::from_str(text).map_err(|_| "invalid JSON")?;
    if !value.is_object() {
        return Err("expected one object");
    }
    Ok(value)
}

pub(super) fn proposal(text: &str) -> Result<super::Proposal, &'static str> {
    let value = object(text)?;
    for items in [
        &value["criteria"],
        &value["criteria_updates"],
        &value["arguments"]["effects"],
    ] {
        if items
            .as_array()
            .is_some_and(|a| a.iter().any(|i| !i.is_object()))
        {
            return Err("expected object entries");
        }
    }
    let limits = &value["arguments"]["limits"];
    if !limits.is_null() && !limits.is_object() {
        return Err("expected limits object");
    }
    serde_json::from_value(value).map_err(|_| "expected one complete Planner JSON object")
}
