use std::fmt::Write;

use anyhow::{Result, bail, ensure};
use serde::Serialize;

use super::{Format, device_usage, matches_id, unique, width};
use crate::remote::device::{self, KeyInfo};

#[derive(Serialize)]
struct Key {
    #[serde(flatten)]
    info: KeyInfo,
    #[serde(rename = "type")]
    kind: &'static str,
    device: Option<String>,
}

fn inventory() -> Result<Vec<Key>> {
    let mut rows = Vec::new();
    for (info, device) in device::inventory()? {
        let kind = if info.name == "host" {
            "host"
        } else {
            "client"
        };
        rows.push(Key { info, kind, device });
    }
    rows.sort_by(|a, b| a.info.id.cmp(&b.info.id));
    Ok(rows)
}

fn find(id: &str) -> Result<Key> {
    unique(
        inventory()?
            .into_iter()
            .filter(|k| matches_id(&k.info.id, id)),
        "key",
        id,
    )
}

fn table(rows: &[Key]) -> String {
    if rows.is_empty() {
        return "No Teal keys found.".into();
    }
    let width = width(rows.iter().map(|r| r.info.id.as_str()));
    let mut out = format!(
        "{:<width$}  {:<6}  {:<12}  {:<12}  DEVICE\n",
        "ID", "TYPE", "BACKEND", "STATUS"
    );
    for row in rows {
        let _ = writeln!(
            out,
            "{:<width$.width$}  {:<6}  {:<12}  {:<12}  {}",
            row.info.id,
            row.kind,
            row.info.backend,
            row.info.status,
            row.device.as_deref().unwrap_or("-")
        );
    }
    out
}

pub(super) fn run(args: &[&str], format: Format) -> Result<()> {
    match (args, format) {
        (["create" | "show" | "delete", name, ..], _) if name.starts_with('-') => {
            bail!("{}", device_usage(&["keys", args[0]]))
        }
        ([] | ["list"], _) => format.print(&inventory()?, |rows| table(rows)),
        (["show", id], _) => format.print(&find(id)?, |row| {
            let k = &row.info;
            format!("ID:         {}\nType:       {}\nDevice:     {}\nName:       {}\nAlgorithm:  ECDSA P-256\nBackend:    {}\nLocator:    {}\nStatus:     {}",
                k.id, row.kind, row.device.as_deref().unwrap_or("-"), k.name, k.backend, k.locator, k.status)
        }),
        (["create", name, handles @ ..], Format::Text) if matches!(handles, [] | ["--init-parent"] | [_, _]) => {
            println!("{name} {}", device::create(name, handles)?);
            Ok(())
        }
        (["delete", id, "--confirm"], Format::Text) => {
            let key = find(id)?;
            ensure!(key.kind != "host" || id.len() == key.info.id.len(),
                "deleting the service key breaks trust for all clients; use the full ID from `teal +ssh --devices keys show {id}`");
            device::delete(&key.info.name, &key.info.id)
        }
        _ => bail!("{}", device_usage(&[&["keys"][..], args].concat())),
    }
}
