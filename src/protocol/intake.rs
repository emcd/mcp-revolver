//! Single-pass, duplicate-aware JSON-RPC client frame intake.
//!
//! Decodes each upstream JSON-RPC line into the authoritative
//! [`serde_json::Value`] in a single `serde_json` pass while detecting
//! repeated keys (after JSON string escape decoding) across the root object,
//! `params`, `params.arguments`, and `params.arguments.environment` before map
//! materialization can collapse them.

use std::collections::HashSet;
use std::fmt;

use serde::de::{self, DeserializeSeed, MapAccess, SeqAccess, Visitor};
use serde_json::{Map, Number, Value};

use crate::error::{Result, RevolverError};

/// Authoritative decoded upstream JSON-RPC frame plus single-pass duplicate-key
/// observations for restart-tool intake.
#[derive(Debug, Clone)]
pub struct ParsedClientFrame {
    /// Authoritative decoded JSON-RPC message value executed by the proxy.
    pub value: Value,
    /// First duplicate decoded JSON object key detected in the root object,
    /// `params`, `params.arguments`, or `params.arguments.environment`.
    pub duplicate_key_error: Option<String>,
    /// Whether any root `method` field (including a shadowed duplicate) equaled
    /// `"tools/call"`.
    pub observed_tools_call_method: bool,
    /// Every string `params.name` observed (including shadowed duplicate
    /// `params` or `name` entries).
    pub observed_tool_names: Vec<String>,
}

impl ParsedClientFrame {
    /// Reports whether this frame unambiguously or ambiguously targets the
    /// proxy's injected restart tool.
    #[must_use]
    pub fn targets_tool(&self, tool_name: &str) -> bool {
        self.observed_tools_call_method
            && self
                .observed_tool_names
                .iter()
                .any(|name| name == tool_name)
    }
}

/// Parses a single upstream JSON-RPC frame line in one authoritative
/// `serde_json` pass, detecting repeated JSON-decoded keys across the root
/// envelope, `params`, `params.arguments`, and `params.arguments.environment`.
///
/// # Errors
///
/// Returns [`RevolverError::Protocol`] if `line` is not valid single-value
/// JSON.
pub fn parse_client_frame(line: &str) -> Result<ParsedClientFrame> {
    let mut state = IntakeState::default();
    let mut de = serde_json::Deserializer::from_str(line);
    let value = ScopedSeed {
        scope: ObjectScope::Root,
        state: &mut state,
    }
    .deserialize(&mut de)
    .map_err(|err| RevolverError::Protocol(format!("invalid JSON: {err}")))?;
    de.end().map_err(|err| {
        RevolverError::Protocol(format!("invalid JSON: {err}"))
    })?;
    Ok(ParsedClientFrame {
        value,
        duplicate_key_error: state.duplicate_key_error,
        observed_tools_call_method: state.observed_tools_call_method,
        observed_tool_names: state.observed_tool_names,
    })
}

#[derive(Default)]
struct IntakeState {
    duplicate_key_error: Option<String>,
    observed_tools_call_method: bool,
    observed_tool_names: Vec<String>,
}

impl IntakeState {
    fn record_duplicate(&mut self, scope: ObjectScope, key: &str) {
        if self.duplicate_key_error.is_none() {
            self.duplicate_key_error = Some(format!(
                "duplicate JSON key '{key}' in {}",
                scope.label()
            ));
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ObjectScope {
    Root,
    Params,
    Arguments,
    Environment,
    Passthrough,
}

impl ObjectScope {
    const fn label(self) -> &'static str {
        match self {
            Self::Root => "JSON-RPC request object",
            Self::Params => "'params'",
            Self::Arguments => "'params.arguments'",
            Self::Environment => "'params.arguments.environment'",
            Self::Passthrough => "JSON object",
        }
    }

    fn child_scope(self, key: &str) -> Self {
        match (self, key) {
            (Self::Root, "params") => Self::Params,
            (Self::Params, "arguments") => Self::Arguments,
            (Self::Arguments, "environment") => Self::Environment,
            _ => Self::Passthrough,
        }
    }
}

struct ScopedSeed<'a> {
    scope: ObjectScope,
    state: &'a mut IntakeState,
}

impl<'de> DeserializeSeed<'de> for ScopedSeed<'_> {
    type Value = Value;

    fn deserialize<D>(
        self,
        deserializer: D,
    ) -> std::result::Result<Value, D::Error>
    where
        D: de::Deserializer<'de>,
    {
        deserializer.deserialize_any(ScopedVisitor {
            scope: self.scope,
            state: self.state,
        })
    }
}

struct ScopedVisitor<'a> {
    scope: ObjectScope,
    state: &'a mut IntakeState,
}

impl<'de> Visitor<'de> for ScopedVisitor<'_> {
    type Value = Value;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("any valid JSON value")
    }

    fn visit_bool<E>(self, v: bool) -> std::result::Result<Value, E> {
        Ok(Value::Bool(v))
    }

    fn visit_i64<E>(self, v: i64) -> std::result::Result<Value, E> {
        Ok(Value::Number(v.into()))
    }

    fn visit_u64<E>(self, v: u64) -> std::result::Result<Value, E> {
        Ok(Value::Number(v.into()))
    }

    fn visit_f64<E>(self, v: f64) -> std::result::Result<Value, E> {
        Ok(Number::from_f64(v).map_or(Value::Null, Value::Number))
    }

    fn visit_str<E>(self, v: &str) -> std::result::Result<Value, E> {
        Ok(Value::String(v.to_owned()))
    }

    fn visit_string<E>(self, v: String) -> std::result::Result<Value, E> {
        Ok(Value::String(v))
    }

    fn visit_none<E>(self) -> std::result::Result<Value, E> {
        Ok(Value::Null)
    }

    fn visit_unit<E>(self) -> std::result::Result<Value, E> {
        Ok(Value::Null)
    }

    fn visit_seq<A>(self, mut seq: A) -> std::result::Result<Value, A::Error>
    where
        A: SeqAccess<'de>,
    {
        let mut items = Vec::new();
        while let Some(elem) = seq.next_element::<Value>()? {
            items.push(elem);
        }
        Ok(Value::Array(items))
    }

    fn visit_map<A>(self, mut map: A) -> std::result::Result<Value, A::Error>
    where
        A: MapAccess<'de>,
    {
        let track_duplicates = self.scope != ObjectScope::Passthrough;
        let mut seen: HashSet<String> = HashSet::new();
        let mut out = Map::new();

        while let Some(key) = map.next_key::<String>()? {
            if track_duplicates && !seen.insert(key.clone()) {
                self.state.record_duplicate(self.scope, &key);
            }
            let child_scope = self.scope.child_scope(&key);
            let value = if child_scope == ObjectScope::Passthrough {
                map.next_value::<Value>()?
            } else {
                map.next_value_seed(ScopedSeed {
                    scope: child_scope,
                    state: self.state,
                })?
            };
            if self.scope == ObjectScope::Root
                && key == "method"
                && value.as_str() == Some("tools/call")
            {
                self.state.observed_tools_call_method = true;
            }
            if self.scope == ObjectScope::Params
                && key == "name"
                && let Some(tool_name) = value.as_str()
            {
                self.state.observed_tool_names.push(tool_name.to_owned());
            }
            out.insert(key, value);
        }
        Ok(Value::Object(out))
    }
}
