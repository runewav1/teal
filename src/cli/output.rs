//! Keep text layout out of machine-readable results.

use std::fmt::Write;

use anyhow::Result;
use serde::Serialize;

use super::style::Style;

/// Align plain labels before adding ANSI styling.
pub(super) fn row(out: &mut String, style: Style, label: &str, value: &str) {
    let padding = 18usize.saturating_sub(label.chars().count());
    let label = style.bold(label);
    let _ = writeln!(out, "  {label}{:padding$}  {value}", "");
}

#[derive(Clone, Copy)]
pub(super) enum Format {
    Text,
    Json,
}

impl Format {
    pub fn print<T: Serialize>(self, value: &T, text: impl FnOnce(&T) -> String) -> Result<()> {
        let output = self.render(value, text)?;
        println!("{}", output.trim_end_matches('\n'));
        Ok(())
    }

    pub fn render<T: Serialize + ?Sized>(
        self,
        value: &T,
        text: impl FnOnce(&T) -> String,
    ) -> Result<String> {
        match self {
            Self::Text => Ok(text(value)),
            Self::Json => Ok(serde_json::to_string(value)?),
        }
    }
}
