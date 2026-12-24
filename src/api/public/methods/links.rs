use super::{Pagination, Rows, private};
use crate::api::public::inspection::Selection;
use anyhow::{Result, ensure};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct Request {
    #[serde(flatten)]
    rows: Rows,
    /// Omit to include both paths and URLs.
    kind: Option<Kind>,
    /// Case-insensitive suffixes such as ["png","jpg"]. Also recognizes bare
    /// filenames when filtering. No files are opened or checked for existence.
    #[serde(default)]
    extensions: Vec<String>,
}

#[derive(Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Kind {
    Url,
    Path,
}

#[derive(Serialize, JsonSchema)]
struct Link {
    kind: Kind,
    /// Visible text, joined over soft wraps.
    text: String,
    /// URI or path as detected. This may differ from an OSC 8 label.
    target: String,
    /// True for a hyperlink supplied by the terminal program.
    osc8: bool,
    #[serde(flatten)]
    range: Selection,
}

#[derive(Serialize, JsonSchema)]
pub(super) struct Response {
    #[serde(flatten)]
    page: Pagination,
    /// Inclusive cell ranges. Follow next even on an empty page. Logical lines
    /// over the interactive detector's 16,384-cell budget are skipped.
    links: Vec<Link>,
}

impl Request {
    pub(super) fn run(&self, owner: &private::Owner<'_>, token: Option<u64>) -> Result<Response> {
        let extensions: Vec<_> = self
            .extensions
            .iter()
            .map(|ext| ext.strip_prefix('.').unwrap_or(ext))
            .collect();
        ensure!(
            extensions.iter().all(|ext| !ext.is_empty()
                && !ext.contains(['/', '\\', '?', '#'])
                && !ext.contains(char::is_whitespace)),
            "bad_request: expected file extensions"
        );
        let rows = &self.rows;
        let data = owner.selected(token, &rows.id)?.links(
            rows.start,
            rows.limit,
            !extensions.is_empty(),
        )?;
        let page = Pagination::from(&data);
        let links = data
            .content
            .into_iter()
            .filter_map(|item| {
                let kind = if item.path { Kind::Path } else { Kind::Url };
                if self.kind.as_ref().is_some_and(|wanted| *wanted != kind)
                    || !matches_extension(&item.target, &extensions)
                {
                    return None;
                }
                Some(Link {
                    kind,
                    text: item.text,
                    target: item.target,
                    osc8: item.osc8,
                    range: item.range.into(),
                })
            })
            .collect();
        Ok(Response { page, links })
    }
}

#[test]
fn suffixes_match_complete_extensions_and_ignore_url_parameters() {
    for target in [
        "./cat.png",
        "https://example.org/a.PNG?q=1#x",
        r"C:\Pictures\猫.Png",
    ] {
        assert!(matches_extension(target, &["png"]));
    }
    for target in [
        "catpng",
        "x.png.bak",
        "https://example.org/?x=cat.png",
        "猫",
    ] {
        assert!(!matches_extension(target, &["png"]));
    }
}

fn matches_extension(target: &str, extensions: &[&str]) -> bool {
    if extensions.is_empty() {
        return true;
    }
    let path = target.split(['?', '#']).next().unwrap_or_default();
    extensions.iter().any(|ext| {
        let Some(start) = path.len().checked_sub(ext.len()) else {
            return false;
        };
        path.get(..start)
            .is_some_and(|prefix| prefix.ends_with('.'))
            && path[start..].eq_ignore_ascii_case(ext)
    })
}
