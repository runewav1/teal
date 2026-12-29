//! Typed JSON dispatch. Only discovery and resource projections need a value tree.

use anyhow::{Context, Result, ensure};
use schemars::JsonSchema;
use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Map, Value, json};

use crate::api::{Operation, PREFIX, Query};

impl Query {
    pub(crate) fn encode(&self) -> Result<String> {
        let mut bytes = PREFIX.as_bytes().to_vec();
        serde_json::to_writer(&mut bytes, self)?;
        Ok(String::from_utf8(bytes)?)
    }

    pub(crate) fn decode(body: &str) -> Result<Self> {
        Ok(serde_json::from_str(body)?)
    }
}

pub(crate) fn call(method: String, text: &str, target: Option<String>) -> Result<Operation> {
    let mut args: Value = serde_json::from_str(text).context("invalid method arguments")?;
    ensure!(args.is_object(), "expected a JSON argument object");
    if let Some(target) = target {
        ensure!(
            method.starts_with("terminal.") && method != "terminal.list",
            "target requires a single-terminal method"
        );
        ensure!(args.get("id").is_none(), "choose either a target or an id");
        args["id"] = Value::String(target);
    }
    Ok(Operation::Call { method, args })
}

pub(in crate::api) struct Resources<'a> {
    pub(in crate::api) query: &'a Query,
    values: Map<String, Value>,
    reply: Option<String>,
}

impl<'a> Resources<'a> {
    pub(in crate::api) fn new(query: &'a Query) -> Self {
        Self {
            query,
            values: Map::new(),
            reply: None,
        }
    }

    pub(in crate::api) fn method<I: DeserializeOwned + JsonSchema, O: Serialize + JsonSchema>(
        &mut self,
        name: &str,
        description: &str,
        handler: impl FnOnce(I) -> Result<O>,
    ) -> Result<()> {
        let value = match &self.query.operation {
            Operation::List => json!(description),
            Operation::Describe
                if self.query.paths.is_empty() || self.query.paths.iter().any(|p| p == name) =>
            {
                json!({
                    "name": name,
                    "description": description,
                    "input_schema": schemars::schema_for!(I),
                    "output_schema": schemars::schema_for!(O),
                })
            }
            Operation::Call { method, args } if method == name => {
                ensure!(args.is_object(), "bad_request: expected a JSON object");
                let input = I::deserialize(args)
                    .map_err(|err| anyhow::anyhow!("bad_request: {name}: {err}"))?;
                self.reply = Some(serde_json::to_string(&handler(input)?)?);
                return Ok(());
            }
            _ => return Ok(()),
        };
        self.values.insert(name.into(), value);
        Ok(())
    }

    pub(in crate::api) fn add<T: Serialize + JsonSchema>(
        &mut self,
        name: &str,
        summary: &str,
        resolve: impl FnOnce() -> Result<T>,
    ) -> Result<()> {
        let paths = &self.query.paths;
        if !paths.is_empty()
            && !paths
                .iter()
                .any(|path| path.split('.').next() == Some(name))
        {
            return Ok(());
        }
        let value = match self.query.operation {
            Operation::Call { .. } => return Ok(()),
            Operation::List => json!(summary),
            Operation::Describe => json!({"summary": summary, "schema": schemars::schema_for!(T)}),
            Operation::Read => serde_json::to_value(resolve()?)?,
        };
        self.values.insert(name.into(), value);
        Ok(())
    }

    /// Only satisfy a selection if the entire request belongs to this registry.
    pub(in crate::api) fn covers_selection(&self) -> bool {
        match self.query.operation {
            Operation::Call { .. } => self.reply.is_some(),
            Operation::List => false,
            Operation::Read | Operation::Describe => {
                !self.query.paths.is_empty()
                    && self.query.paths.iter().all(|path| {
                        let key = if self.query.operation == Operation::Read {
                            path.split('.').next().unwrap_or_default()
                        } else {
                            path.as_str()
                        };
                        self.values.contains_key(key)
                    })
            }
        }
    }

    pub(in crate::api) fn finish(self) -> Result<String> {
        if let Operation::Call { method, .. } = &self.query.operation {
            return self
                .reply
                .with_context(|| format!("method_not_found: {method}"));
        }
        let root = Value::Object(self.values);
        let select = |path: &str| -> Result<&Value> {
            if self.query.operation == Operation::Describe {
                return root
                    .get(path)
                    .with_context(|| format!("unknown API resource or method: {path}"));
            }
            let mut value = &root;
            for key in path.split('.') {
                value = match value {
                    Value::Array(items) => key.parse::<usize>().ok().and_then(|i| items.get(i)),
                    _ => value.get(key),
                }
                .with_context(|| format!("unknown or unavailable API path: {path}"))?;
            }
            Ok(value)
        };
        Ok(match self.query.paths.as_slice() {
            [] => serde_json::to_string(&root)?,
            [path] => serde_json::to_string(select(path)?)?,
            paths => {
                let fields = paths
                    .iter()
                    .map(|path| Ok((path, select(path)?)))
                    .collect::<Result<std::collections::BTreeMap<_, _>>>()?;
                serde_json::to_string(&fields)?
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn targeted_call_round_trips_without_ambiguous_ids() -> Result<()> {
        let call_read = |args| call("terminal.read".into(), args, Some("pane:1".into()));
        assert!(call_read("[]").is_err());
        assert!(call_read(r#"{"id":"pane:2"}"#).is_err());
        assert!(call("action.run".into(), "{}", Some("self".into())).is_err());
        let query = Query {
            operation: call_read("{}")?,
            ..Default::default()
        };
        let wire = query.encode()?;
        let decoded = Query::decode(wire.strip_prefix(PREFIX).unwrap())?;
        assert!(decoded.operation == query.operation);
        Ok(())
    }
}
