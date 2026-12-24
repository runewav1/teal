//! Human-readable CLI output. Escape terminal controls in untrusted text.

use crate::api::Operation;
use serde_json::Value;
use std::io::{self, Write};

#[derive(Clone, Copy)]
pub(crate) enum Capture {
    Text,
    Rows,
    Search,
    Links,
}

impl Capture {
    pub(crate) fn for_operation(operation: &Operation) -> Option<Self> {
        let Operation::Call { method, .. } = operation else {
            return None;
        };
        match method.as_str() {
            "terminal.read" | "terminal.format" => Some(Self::Text),
            "terminal.rows" => Some(Self::Rows),
            "terminal.search" => Some(Self::Search),
            "terminal.links" => Some(Self::Links),
            _ => None,
        }
    }

    pub(crate) fn write(
        self,
        out: &mut impl Write,
        metadata: &mut impl Write,
        reply: &str,
    ) -> anyhow::Result<()> {
        let value: Value = serde_json::from_str(reply)?;
        use anyhow::Context;
        if matches!(self, Self::Links) {
            for link in value["links"].as_array().context("missing links")? {
                let start = &link["start"];
                let kind = link["kind"].as_str().context("missing target kind")?;
                write!(out, "{}:{}\t{kind}\t", start["row"], start["col"])?;
                content(out, link["target"].as_str().context("missing link target")?)?;
            }
        } else if matches!(self, Self::Search) {
            for item in value["matches"]
                .as_array()
                .context("missing search matches")?
            {
                let row = item["row"].as_u64().context("missing match row")?;
                write!(out, "{row}\t")?;
                content(out, item["text"].as_str().context("missing match text")?)?;
            }
        } else {
            content(
                out,
                value["content"]
                    .as_str()
                    .context("missing terminal content")?,
            )?;
        }
        if !matches!(self, Self::Text) {
            out.flush()?;
            // Older owners omit start, limit and count.
            let mut separator = "";
            for key in ["start", "limit", "count", "total", "viewport", "next"] {
                if let Some(field) = value.get(key) {
                    write!(metadata, "{separator}{key}={field}")?;
                    separator = " ";
                }
            }
            writeln!(metadata)?;
        }
        Ok(())
    }
}

/// Preserve paths, quotes, tabs and indentation. Never replay control sequences.
fn content(out: &mut impl Write, text: &str) -> io::Result<()> {
    let mut rest = text;
    while let Some(index) = rest.find(|c: char| c.is_control() && !matches!(c, '\n' | '\t')) {
        out.write_all(&rest.as_bytes()[..index])?;
        let control = rest[index..].chars().next().unwrap();
        write!(out, "{}", control.escape_debug())?;
        rest = &rest[index + control.len_utf8()..];
    }
    out.write_all(rest.as_bytes())?;
    if !text.is_empty() && !text.ends_with('\n') {
        writeln!(out)?;
    }
    Ok(())
}

pub(crate) fn write(out: &mut impl Write, reply: &str, names_only: bool) -> anyhow::Result<()> {
    if names_only {
        let names: serde_json::Map<String, Value> = serde_json::from_str(reply)?;
        for name in names.keys() {
            writeln!(out, "{name}")?;
        }
    } else {
        pretty(out, &serde_json::from_str(reply)?, 0)?;
    }
    Ok(())
}

fn pretty(out: &mut impl Write, value: &Value, indent: usize) -> io::Result<()> {
    match value {
        Value::Object(items) if !items.is_empty() => {
            for (key, item) in items {
                write!(out, "{:indent$}{}:", "", key.escape_debug())?;
                child(out, item, indent)?;
            }
        }
        Value::Array(items) if !items.is_empty() => {
            for item in items {
                write!(out, "{:indent$}-", "")?;
                child(out, item, indent)?;
            }
        }
        Value::String(text) => {
            for (i, line) in text.split('\n').enumerate() {
                if i > 0 {
                    write!(out, "{:indent$}", "")?;
                }
                writeln!(out, "{}", line.escape_debug())?;
            }
        }
        _ => writeln!(out, "{value}")?,
    }
    Ok(())
}

fn child(out: &mut impl Write, value: &Value, indent: usize) -> io::Result<()> {
    if value.as_object().is_some_and(|o| !o.is_empty())
        || value.as_array().is_some_and(|a| !a.is_empty())
    {
        writeln!(out)?;
    } else {
        write!(out, " ")?;
    }
    pretty(out, value, indent + 2)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn multiline_content_and_names() {
        let mut out = Vec::new();
        let input = r#"{"content":"hello\n\u001b[0m","empty":[]}"#;
        write(&mut out, input, false).unwrap();
        assert_eq!(out, b"content: hello\n  \\u{1b}[0m\nempty: []\n");
        out.clear();
        write(&mut out, input, true).unwrap();
        assert_eq!(out, b"content\nempty\n");
    }

    #[test]
    fn links_show_coordinates_and_escape_controls() {
        let mut out = Vec::new();
        let mut meta = Vec::new();
        Capture::Links.write(&mut out,&mut meta,
            r#"{"links":[{"start":{"row":8,"col":2},"kind":"path","target":"./a\u001b.png"}],"next":20}"#).unwrap();
        assert_eq!(out, b"8:2\tpath\t./a\\u{1b}.png\n");
        assert_eq!(meta, b"next=20\n");
    }

    #[test]
    fn capture_keeps_literal_content_and_separates_metadata() {
        let mut out = Vec::new();
        let mut meta = Vec::new();
        let reply = r#"{"content":"content:\n  C:\\it's\t日本語\u001b\n","total":4,"start":2,"count":2,"limit":10,"next":null,"viewport":1}"#;
        Capture::Rows.write(&mut out, &mut meta, reply).unwrap();
        assert_eq!(out, "content:\n  C:\\it's\t日本語\\u{1b}\n".as_bytes());
        assert_eq!(
            meta,
            b"start=2 limit=10 count=2 total=4 viewport=1 next=null\n"
        );
        out.clear();
        meta.clear();
        Capture::Text
            .write(&mut out, &mut meta, r#"{"content":""}"#)
            .unwrap();
        assert!(out.is_empty() && meta.is_empty());
        Capture::Search
            .write(
                &mut out,
                &mut meta,
                r#"{"matches":[{"row":7,"text":"  error"}],"next":9}"#,
            )
            .unwrap();
        assert_eq!(out, b"7\t  error\n");
        assert_eq!(meta, b"next=9\n");
    }
}
