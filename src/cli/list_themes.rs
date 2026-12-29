//! `+list themes`.

use anyhow::Result;

use super::args;
use crate::config::themes::{self, ColorFilter};

pub fn run(argv: &[&str]) -> Result<u8> {
    let mut path_names = false;
    let mut color = ColorFilter::All;
    let mut words = argv.iter().copied();
    while let Some(arg) = words.next() {
        match args::split_long(arg) {
            Some(("path", value)) => path_names = args::flag("path", value)?,
            Some(("plain", value)) => {
                args::flag("plain", value)?;
            }
            Some(("color", value)) => {
                color = match args::value("color", value, &mut words)? {
                    "all" => ColorFilter::All,
                    "dark" => ColorFilter::Dark,
                    "light" => ColorFilter::Light,
                    _ => anyhow::bail!("--color must be all, dark, or light"),
                };
            }
            _ => anyhow::bail!("+list themes: unexpected argument `{arg}`"),
        }
    }

    let themes = themes::list();
    if themes.is_empty() {
        eprintln!("No themes found.");
        return Ok(1);
    }
    for theme in themes.into_iter().filter(|theme| color.includes(theme)) {
        if path_names {
            println!(
                "{} ({}) {}",
                theme.name,
                theme.location,
                theme.path.display()
            );
        } else {
            println!("{} ({})", theme.name, theme.location);
        }
    }
    Ok(0)
}
