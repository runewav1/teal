//! File-backed queries available with or without an owner.

use anyhow::Result;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::{Resources, methods::Empty};
use crate::api::private::{self, themes};

#[derive(Serialize, JsonSchema)]
struct Profile {
    /// Profile filename, used as the profile argument.
    id: String,
    name: String,
    command: String,
    environment: Option<&'static str>,
    distro: Option<String>,
}

#[derive(Deserialize, Serialize, JsonSchema, Default)]
#[serde(rename_all = "lowercase")]
enum Color {
    #[default]
    All,
    Dark,
    Light,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ThemeList {
    /// Filter by background brightness.
    #[serde(default)]
    color: Color,
}

#[derive(Serialize, JsonSchema)]
struct Theme {
    name: String,
    location: &'static str,
    path: String,
}

impl Resources<'_> {
    pub(super) fn catalog_methods(&mut self) -> Result<()> {
        self.method(
            "profile.list",
            "List terminal profiles by ID for splits and floating panes",
            |_: Empty| {
                Ok(private::profiles()?
                    .into_iter()
                    .map(|p| Profile {
                        id: p.id,
                        name: p.name,
                        command: p.command,
                        environment: p.environment,
                        distro: p.distro,
                    })
                    .collect::<Vec<_>>())
            },
        )?;
        self.method(
            "theme.list",
            "List installed themes and their paths",
            |query: ThemeList| {
                let color = match query.color {
                    Color::All => themes::ColorFilter::All,
                    Color::Dark => themes::ColorFilter::Dark,
                    Color::Light => themes::ColorFilter::Light,
                };
                Ok(themes::list()
                    .into_iter()
                    .filter(|theme| color.includes(theme))
                    .map(|theme| Theme {
                        name: theme.name,
                        location: theme.location,
                        path: theme.path.to_string_lossy().into_owned(),
                    })
                    .collect::<Vec<_>>())
            },
        )
    }
}
