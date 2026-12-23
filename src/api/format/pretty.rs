//! Human-readable CLI output. Escape terminal controls in untrusted text.

use serde_json::Value;
use std::io::{self, Write};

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
}
