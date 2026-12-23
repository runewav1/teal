//! A short-lived local editor view. Only names and their original revisions
//! travel back to the owner; the edited text is never a service command.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::io::Read;
use std::path::Path;
use std::process::Command;

use anyhow::{Context, Result, ensure};

use crate::attachment::{PtyId, SessionName};

struct Entry {
    revision: u64,
    name: SessionName,
}

#[derive(Default)]
struct Document {
    entries: BTreeMap<PtyId, Entry>,
    text: String,
}

fn elapsed(seconds: u64) -> String {
    match seconds {
        0..60 => format!("{seconds}s"),
        60..3600 => format!("{}m", seconds / 60),
        _ => format!("{}h {}m", seconds / 3600, seconds / 60 % 60),
    }
}

impl Document {
    fn new(rows: &str) -> Result<Self> {
        let mut doc = Self::default();
        doc.text.push_str(
            "# Teal sessions · Edit names, save and exit. Only name fields are applied.\n",
        );
        for row in rows.lines() {
            let fields: Vec<_> = row.split('\t').collect();
            let [id, revision, status, grid, age, input, name] = fields.as_slice() else {
                anyhow::bail!("invalid session description");
            };
            let id = id.parse()?;
            let entry = Entry {
                revision: revision.parse()?,
                name: name.parse()?,
            };
            ensure!(
                doc.entries.insert(id, entry).is_none(),
                "duplicate session ID"
            );
            ensure!(
                matches!(*status, "attached" | "detached")
                    && grid.chars().all(|c| c.is_ascii_digit() || c == 'x'),
                "invalid session metadata"
            );
            let age = elapsed(age.parse()?);
            let last = if *input == "-" {
                "never".into()
            } else {
                format!("{} ago", elapsed(input.parse()?))
            };
            writeln!(
                doc.text,
                "\n[session {id}]\n# {status} · {grid} · age: {age} · last input: {last}\nname = {name}"
            )?;
        }
        Ok(doc)
    }

    fn changes(&self, text: &str) -> (String, usize) {
        let mut seen = BTreeSet::new();
        let mut invalid = BTreeSet::new();
        let mut names = BTreeMap::new();
        let mut current = None;
        for line in text.trim_start_matches('\u{feff}').lines().map(str::trim) {
            if line.is_empty() {
                current = None;
            } else if line.starts_with('[') {
                current = line
                    .strip_prefix("[session ")
                    .and_then(|s| s.strip_suffix(']'))
                    .and_then(|id| id.parse::<PtyId>().ok())
                    .filter(|id| self.entries.contains_key(id));
                if let Some(id) = current
                    && !seen.insert(id)
                {
                    invalid.insert(id);
                }
            } else if let Some(id) = current
                && let Some((key, value)) = line.split_once('=')
                && key.trim() == "name"
            {
                let value = value.trim();
                match value.parse::<SessionName>() {
                    Ok(name) if value != "*" && !names.contains_key(&id) => {
                        names.insert(id, name);
                    }
                    _ => {
                        invalid.insert(id);
                    }
                }
            }
        }
        let mut request = String::new();
        let mut skipped = 0;
        for (id, original) in &self.entries {
            match names.get(id) {
                Some(name) if !invalid.contains(id) => {
                    if name != &original.name {
                        writeln!(request, "{id}\t{}\t{name}", original.revision).unwrap();
                    }
                }
                _ => skipped += 1,
            }
        }
        (request, skipped)
    }
}

fn editor(path: &Path) -> Result<()> {
    let line = crate::config::Config::load()
        .app
        .editor
        .or_else(|| {
            ["VISUAL", "EDITOR"]
                .into_iter()
                .find_map(|key| std::env::var(key).ok().filter(|v| !v.is_empty()))
        })
        .unwrap_or_else(|| if cfg!(windows) { "notepad.exe" } else { "vi" }.into());
    let args = if Path::new(&line).is_file() {
        vec![line]
    } else {
        crate::session::split_command_line(&line)
    };
    let (program, args) = args.split_first().context("missing editor executable")?;
    let status = Command::new(program)
        .args(args)
        .arg(path)
        .status()
        .with_context(|| format!("cannot launch editor {program}"))?;
    ensure!(
        status.success(),
        "editor exited unsuccessfully; no sessions changed"
    );
    Ok(())
}

pub(super) fn popup() -> Result<()> {
    let host = std::env::var("TEAL_EDIT_HOST").ok();
    match edit(host.as_deref()) {
        Ok(None) => return Ok(()),
        Ok(Some(message)) => eprintln!("{message}"),
        Err(err) => eprintln!("Could not edit sessions: {err:#}"),
    }
    eprintln!("Press Enter to close.");
    std::io::stdin().read_line(&mut String::new())?;
    Ok(())
}

pub(super) fn run(host: Option<&str>) -> Result<()> {
    if std::env::var(crate::session::PANE_TOKEN_ENV).is_err() {
        return crate::app::run_session_editor(host);
    }
    let action = crate::input::binding::Action::EditSessions(host.map(str::to_owned)).to_string();
    let context = super::api::request(
        crate::api::Query {
            paths: vec!["action".into()],
            ..Default::default()
        },
        None,
        false,
    )?;
    let query = if context.trim() == "null" {
        crate::api::Query {
            operation: crate::api::Operation::Call {
                method: "action.run".into(),
                args: serde_json::json!({ "id": action }),
            },
            ..Default::default()
        }
    } else {
        crate::api::Query {
            operation: crate::api::Operation::Call {
                method: "action.submit".into(),
                args: serde_json::json!({ "binding": action }),
            },
            ..Default::default()
        }
    };
    super::api::request(query, None, false)?;
    Ok(())
}

fn edit(host: Option<&str>) -> Result<Option<String>> {
    let remote = host.map(super::management).transpose()?;
    let rows = match &remote {
        Some(client) => String::from_utf8(client.request("__sessions", &[])?)?,
        None => super::service::describe_sessions()?,
    };
    let doc = Document::new(&rows)?;
    if doc.entries.is_empty() {
        return Ok(Some("No running sessions.".into()));
    }
    // Read by path after exit: many editors save via an atomic replacement.
    let dir = tempfile::Builder::new()
        .prefix("teal-sessions-")
        .tempdir()?;
    let path = dir.path().join("sessions.txt");
    let destination = host.unwrap_or("local service");
    std::fs::write(&path, format!("# Host: {destination}\n{}", doc.text))?;
    editor(&path)?;
    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let mut text = String::new();
    const LIMIT: usize = 1024 * 1024;
    file.take(LIMIT as u64 + 1).read_to_string(&mut text)?;
    ensure!(text.len() <= LIMIT, "session document exceeds 1 MiB");
    let (request, mut skipped) = doc.changes(&text);
    drop(dir);
    if !request.is_empty() {
        ensure!(
            request.len() + "rename\n".len() <= crate::control::MAX_REQUEST,
            "too many renames in one edit; edit fewer sessions at once"
        );
        let response = match &remote {
            Some(client) => String::from_utf8(client.request("__rename", request.as_bytes())?)?,
            None => super::service::rename_sessions(&request)?,
        };
        let applied: usize = response.parse()?;
        skipped += request
            .lines()
            .count()
            .checked_sub(applied)
            .context("invalid rename count")?;
    }
    Ok((skipped != 0)
        .then(|| format!("Skipped {skipped} missing, invalid or conflicting session entries.")))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn document() -> Document {
        Document::new("1\t101\tattached\t80x24\t60\t-\t1\n4\t104\tdetached\t90x40\t100\t5\tbuild\n")
            .unwrap()
    }

    #[test]
    fn metadata_is_display_only_and_sections_follow_ids() {
        let doc = document();
        assert_eq!(doc.changes(&doc.text), (String::new(), 0));
        let text = "\u{feff}[session 4]\r\n# edited\r\nname = cargo = test\r\n[session 1]\r\nname = dev 🦀";
        assert_eq!(
            doc.changes(text),
            ("1\t101\tdev 🦀\n4\t104\tcargo = test\n".into(), 0)
        );
    }

    #[test]
    fn damaged_sections_cannot_erase_sessions_or_block_independent_changes() {
        let doc = document();
        assert_eq!(doc.changes(""), (String::new(), 2));
        for damaged in [
            "",
            "name = bad",
            "[session 99]\nname = bad",
            "[session 4]\nname = *",
            "[session 4]\nname = first\nname = last",
            "[session 4]\nname = first\n[session 4]\nname = last",
        ] {
            assert_eq!(
                doc.changes(&format!("[session 1]\nname = dev\n\n{damaged}")),
                ("1\t101\tdev\n".into(), 1)
            );
        }
    }
}
