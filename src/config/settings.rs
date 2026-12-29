//! Edit only the explicitly selected setting. Includes and themes are read-only.

use std::{fs, io::Write, path::Path};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize, de::IntoDeserializer};
use serde_json::Value;
use toml_edit::{DocumentMut, Item, Table};

use super::{Config, file, toml};

fn path(key: &str) -> Result<std::path::PathBuf> {
    ensure!(toml::field(key).is_some(), "unknown setting: {key}");
    file::default_path().context("cannot locate config.toml")
}

pub(crate) fn get(key: &str) -> Result<Value> {
    let source = match file::read(&path(key)?) {
        Ok(source) => source,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Value::Null),
        Err(err) => return Err(err.into()),
    };
    let doc = source.parse::<DocumentMut>()?;
    let item = key
        .split('.')
        .try_fold(doc.as_item(), |item, part| item.get(part));
    match item.and_then(Item::as_value) {
        Some(value) => Ok(Value::deserialize(value.clone().into_deserializer())?),
        None => Ok(Value::Null),
    }
}

pub(crate) fn set(key: &str, value: &Value) -> Result<()> {
    let path = path(key)?;
    ensure!(
        !value.is_null() && !value.is_object(),
        "expected a scalar or array"
    );
    let original = file::read(&path).context("open the main configuration file")?;
    let mut doc = original.parse::<DocumentMut>()?;
    let mut table = doc.as_table_mut() as &mut dyn toml_edit::TableLike;
    let mut parts = key.split('.').peekable();
    while let Some(part) = parts.next() {
        if parts.peek().is_none() {
            let mut replacement = value.serialize(toml_edit::ser::ValueSerializer::new())?;
            if let Some(old) = table.get_mut(part) {
                let old = old.as_value_mut().context("cannot replace a table")?;
                *replacement.decor_mut() = old.decor().clone();
                *old = replacement;
            } else {
                table.insert(part, Item::Value(replacement));
            }
            break;
        }
        if !table.contains_key(part) {
            table.insert(part, Item::Table(Table::new()));
        }
        table = table
            .get_mut(part)
            .and_then(Item::as_table_like_mut)
            .context("expected a section")?;
    }
    let mut updated = doc.to_string();
    if original.contains("\r\n") {
        updated = updated.replace("\r\n", "\n").replace('\n', "\r\n");
    }
    save(&path, &original, &updated)
}

fn save(path: &Path, original: &str, updated: &str) -> Result<()> {
    let mut candidate = Config::default();
    candidate.load_toml(updated, path);
    candidate.load_pending_includes();
    candidate.finalize();
    if let Some(error) = candidate.diagnostics().first() {
        anyhow::bail!("{error}");
    }
    let actual = fs::canonicalize(path)?;
    let mut pending = tempfile::NamedTempFile::new_in(actual.parent().context("missing parent")?)?;
    pending.write_all(updated.as_bytes())?;
    pending
        .as_file()
        .set_permissions(fs::metadata(&actual)?.permissions())?;
    pending.as_file().sync_all()?;
    ensure!(
        file::read(&actual)? == original,
        "configuration changed while saving"
    );
    pending.persist(actual)?;
    Ok(())
}
