//! Server and terminal methods on the public API surface.

use anyhow::{Result, ensure};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::super::private;
use super::input::{Input, Key, Paste};
use super::resources::{Api, App, Protocols, Terminal};
use super::{API_REVISION, Queued, Resources};

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct Empty {}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct Target {
    /// context (the action origin or caller), self, or an ID from terminal.list.
    #[serde(default = "context_id")]
    pub id: String,
}

pub(super) fn context_id() -> String {
    "context".into()
}

#[derive(Serialize, JsonSchema)]
struct Version {
    app: App,
    api: Api,
    protocols: Protocols,
}

#[derive(Serialize, JsonSchema)]
struct Screen {
    content: String,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct Rows {
    #[serde(default = "context_id")]
    id: String,
    /// Zero-based physical row from the oldest retained row.
    #[serde(default)]
    start: usize,
    /// Maximum rows per call. Defaults to 100.
    #[serde(default = "page_size")]
    #[schemars(range(min = 1, max = 1000))]
    limit: usize,
}

fn page_size() -> usize {
    100
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct Search {
    #[serde(flatten)]
    rows: Rows,
    /// Nonempty literal text. Matches cannot span physical rows.
    #[schemars(length(min = 1))]
    query: String,
    /// Compare Unicode lowercase forms. Original text is returned.
    #[serde(default)]
    ignore_case: bool,
}

#[derive(Serialize, JsonSchema)]
struct RowMatch {
    /// Absolute zero-based row, usable with terminal.scroll.
    row: usize,
    text: String,
}

#[derive(Serialize, JsonSchema)]
struct SearchResult {
    #[serde(flatten)]
    page: Pagination,
    /// Each matching row appears once. Follow next even if this array is empty.
    matches: Vec<RowMatch>,
}

#[derive(Serialize, JsonSchema)]
struct Pagination {
    /// Requested zero-based first physical row.
    start: usize,
    /// Requested maximum number of rows.
    limit: usize,
    /// Physical rows covered, including blank rows.
    count: usize,
    /// Retained rows including the active screen.
    total: usize,
    /// First visible row.
    viewport: usize,
    /// Pass as start for the next page. Live output can shift offsets.
    next: Option<usize>,
}

impl<T> From<&private::Page<T>> for Pagination {
    fn from(page: &private::Page<T>) -> Self {
        let count = page.total.saturating_sub(page.start).min(page.limit);
        let end = page.start + count;
        Self {
            start: page.start,
            limit: page.limit,
            count,
            total: page.total,
            viewport: page.viewport,
            next: (end < page.total).then_some(end),
        }
    }
}

#[derive(Serialize, JsonSchema)]
struct Page {
    #[serde(flatten)]
    page: Pagination,
    /// Physical rows separated by newlines. Trailing blank rows are omitted.
    content: String,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct Read {
    #[serde(default = "context_id")]
    id: String,
    #[serde(default)]
    source: Source,
    /// Trim trailing whitespace on each line.
    #[serde(default)]
    trim: bool,
    /// Join soft-wrapped rows. Set false for physical lines.
    #[serde(default = "unwrap_lines")]
    unwrap: bool,
}

fn unwrap_lines() -> bool {
    true
}

#[derive(Default, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum Source {
    /// Visible rows, including any scrolled history.
    #[default]
    Viewport,
    /// The program's current screen, regardless of scroll position.
    Active,
    /// Selected text, or an empty string when nothing is selected.
    Selection,
    /// Inclusive bounds in terminal.rows coordinates, without changing selection.
    Range(super::inspection::Selection),
}

impl From<Source> for private::TextSource {
    fn from(source: Source) -> Self {
        match source {
            Source::Viewport => private::TextSource::Viewport,
            Source::Active => private::TextSource::Active,
            Source::Selection => private::TextSource::Selection,
            Source::Range(range) => private::TextSource::Range(range.into()),
        }
    }
}

impl Resources<'_> {
    pub(super) fn version_method(&mut self) -> Result<()> {
        self.method(
            "server.version",
            "Owner build, API revision and wire protocols",
            |_: Empty| {
                Ok(Version {
                    app: private::app_info().into(),
                    api: Api {
                        revision: API_REVISION,
                    },
                    protocols: private::protocols()?.into(),
                })
            },
        )
    }

    pub(super) fn methods(&mut self, owner: &private::Owner<'_>) -> Result<()> {
        let token = self.query.token;
        let terminal = |id: &str| owner.selected(token, id);
        self.method(
            "terminal.list",
            "List this owner's terminals",
            |_: Empty| {
                Ok(owner
                    .terminals()
                    .iter()
                    .map(|terminal| Terminal::from(terminal.inspect()))
                    .collect::<Vec<_>>())
            },
        )?;
        self.inspection_methods(owner)?;
        self.method(
            "terminal.rows",
            "Page through scrollback and active rows without moving the viewport",
            |request: Rows| {
                let page = terminal(&request.id)?.rows(request.start, request.limit)?;
                Ok(Page {
                    page: Pagination::from(&page),
                    content: page.content,
                })
            },
        )?;
        self.method(
            "terminal.links",
            "List URLs, paths and OSC 8 targets beginning in a page of retained rows, without scrolling",
            |request: links::Request| request.run(owner, token),
        )?;
        self.method(
            "terminal.search",
            "Find literal text in one page of physical rows without moving the viewport",
            |search: Search| {
                ensure!(
                    !search.query.is_empty() && !search.query.contains(['\r', '\n']),
                    "bad_request: query must be nonempty single-line text"
                );
                let rows = search.rows;
                let page = terminal(&rows.id)?.rows(rows.start, rows.limit)?;
                let matches = page
                    .matches(&search.query, search.ignore_case)
                    .map(|(row, text)| RowMatch {
                        row,
                        text: text.to_owned(),
                    })
                    .collect();
                Ok(SearchResult {
                    page: Pagination::from(&page),
                    matches,
                })
            },
        )?;
        for (name, description) in [
            (
                "terminal.read",
                "Read text from the viewport (default), active screen, selection or cell range",
            ),
            ("terminal.format", "Compatibility alias for terminal.read"),
        ] {
            self.method(name, description, |target: Read| {
                let source = private::TextSource::from(target.source);
                Ok(Screen {
                    content: terminal(&target.id)?.capture(source, target.trim, target.unwrap)?,
                })
            })?;
        }
        self.method(
            "terminal.key",
            "Send one key press directly to the program, bypassing keybindings",
            |input: Key| {
                terminal(&input.id)?.send_input(vec![private::InputPart::Key(input.key)])?;
                Ok(Queued { queued: true })
            },
        )?;
        self.method(
            "terminal.input",
            "Queue key presses and pastes as one ordered write without changing focus",
            |input: Input| {
                terminal(&input.id)?.send_input(
                    input
                        .parts
                        .into_iter()
                        .map(private::InputPart::from)
                        .collect(),
                )?;
                Ok(Queued { queued: true })
            },
        )?;
        self.method(
            "terminal.paste",
            "Queue text for a terminal without pressing Enter",
            |paste: Paste| {
                terminal(&paste.id)?.send_input(vec![private::InputPart::Paste(paste.text)])?;
                Ok(Queued { queued: true })
            },
        )
    }
}

mod links;
