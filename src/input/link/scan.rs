//! Enumerate retained logical lines once, preserving byte-to-cell mappings.
use super::{
    Coordinate, Point, Screen, SelectLine, SelectionString, Tag, Target, Wide, detected_target,
    ranges,
};
use crate::terminal::string_map::StringMap;
use anyhow::{Context, Result, ensure};
use std::ops::Range;

pub(crate) struct Occurrence {
    pub start: Coordinate,
    pub end: Coordinate,
    pub text: String,
    pub target: Target,
    pub osc8: bool,
}

/// A wrapped target belongs to the page containing its first cell. Inspect
/// both ends of the logical line so page boundaries never truncate a target.
pub(crate) fn scan(
    screen: &mut Screen,
    rows: Range<usize>,
    filenames: bool,
) -> Result<Vec<Occurrence>> {
    let mut result = Vec::new();
    let mut budget = 8 * 1024 * 1024usize;
    let mut row = rows.start;
    let max_rows = (16_384 / usize::from(screen.pages.cols).max(1)).max(1);
    while row < rows.end {
        let pin = screen
            .pages
            .pin(Point::Screen(Coordinate {
                x: 0,
                y: row.try_into()?,
            }))
            .context("row unavailable")?;
        let Some(sel) = screen.select_line_bounded(
            SelectLine {
                pin,
                whitespace: None,
                semantic_prompt_boundary: false,
            },
            max_rows,
        ) else {
            // Same logical-line size bound as interactive detection.
            row += 1;
            continue;
        };
        let end = screen
            .pages
            .point_from_pin(Tag::Screen, sel.end(&screen.pages))
            .context("row unavailable")?
            .coord();
        row = end.y as usize + 1;
        let line = screen.selection_string_map(SelectionString { sel, trim: false });
        let spans = explicit(screen, &line)?;
        let mut push = |range: Range<usize>, target: Target, osc8: bool| -> Result<()> {
            let first = line.map.get(range.start).context("missing link start")?;
            let start = screen
                .pages
                .point_from_pin(Tag::Screen, first)
                .context("link outside buffer")?
                .coord();
            if !rows.contains(&(start.y as usize)) {
                return Ok(());
            }
            let last = line.map.get(range.end - 1).context("missing link end")?;
            let mut end = screen
                .pages
                .point_from_pin(Tag::Screen, last)
                .context("link outside buffer")?
                .coord();
            if screen.pages.pin_cell(last).wide() == Wide::Wide {
                end.x = end.x.saturating_add(1).min(screen.pages.cols - 1);
            }
            let (Target::Url(uri) | Target::Path(uri)) = &target;
            let bytes = range.len() + uri.len() + 160;
            ensure!(budget >= bytes, "too many links; reduce limit");
            budget -= bytes;
            result.push(Occurrence {
                start,
                end,
                text: line.string[range].to_owned(),
                target,
                osc8,
            });
            Ok(())
        };
        // Explicit hyperlinks own their label, even when it looks like a path.
        let mut gap = 0;
        for (range, uri) in spans {
            detected(&line.string, gap..range.start, filenames, &mut push)?;
            gap = range.end;
            if !uri.chars().any(char::is_control) {
                push(range, Target::uri(uri), true)?;
            }
        }
        detected(&line.string, gap..line.string.len(), filenames, &mut push)?;
    }
    Ok(result)
}

fn detected(
    text: &str,
    gap: Range<usize>,
    filenames: bool,
    push: &mut impl FnMut(Range<usize>, Target, bool) -> Result<()>,
) -> Result<()> {
    for (range, uri) in ranges(&text[gap.clone()], filenames) {
        let range = gap.start + range.start..gap.start + range.end;
        push(range.clone(), detected_target(&text[range], uri), false)?;
    }
    Ok(())
}

fn explicit(screen: &mut Screen, line: &StringMap) -> Result<Vec<(Range<usize>, String)>> {
    let mut spans: Vec<(Range<usize>, String)> = Vec::new();
    let mut bytes = 0;
    for (i, ch) in line.string.char_indices() {
        let Some(pin) = line.map.get(i) else { continue };
        if !screen.pages.pin_cell(pin).is_hyperlink() {
            continue;
        }
        let Some((_, uri)) = screen
            .pages
            .page(pin.node)
            .hyperlink_at(pin.x.into(), pin.y.into())
        else {
            continue;
        };
        let end = i + ch.len_utf8();
        if let Some((span, last)) = spans.last_mut()
            && span.end == i
            && last == uri
        {
            span.end = end;
        } else {
            bytes += uri.len();
            ensure!(
                bytes <= 8 * 1024 * 1024,
                "too many hyperlink bytes in one line"
            );
            spans.push((i..end, uri.to_owned()));
        }
    }
    Ok(spans)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminal::terminal::{Options, Terminal};

    #[test]
    fn wrapped_links_belong_to_their_first_row() {
        let mut t = Terminal::init(Options {
            cols: 12,
            rows: 5,
            ..Default::default()
        })
        .unwrap();
        t.print_string("界 ./long-file.png https://example.org".as_bytes())
            .unwrap();
        let screen = t.screens.active_mut();
        let first = scan(screen, 0..1, false).unwrap();
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].text, "./long-file.png");
        assert_eq!(first[0].start, Coordinate { x: 3, y: 0 });
        assert_eq!(first[0].end, Coordinate { x: 5, y: 1 });
        let rest = scan(screen, 1..5, false).unwrap();
        assert_eq!(rest.len(), 1);
        assert_eq!(rest[0].target, Target::Url("https://example.org".into()));
        assert!(screen.selection.is_none());
    }

    #[test]
    fn explicit_targets_take_priority_and_preserve_wide_labels() {
        let mut t = Terminal::init(Options {
            cols: 30,
            rows: 3,
            ..Default::default()
        })
        .unwrap();
        t.screens
            .active_mut()
            .start_hyperlink(b"file:///photo.jpg", None)
            .unwrap();
        t.print_string("./fake.png界".as_bytes()).unwrap();
        t.screens.active_mut().end_hyperlink();
        t.print_string(b" a.png b.JPG").unwrap();
        let screen = t.screens.active_mut();
        let links = scan(screen, 0..1, true).unwrap();
        assert_eq!(links.len(), 3);
        assert!(links[0].osc8);
        assert_eq!(links[0].text, "./fake.png界");
        assert_eq!(links[0].target, Target::Path("file:///photo.jpg".into()));
        assert_eq!(links[0].end.x, 11);
        assert_eq!(links[1].text, "a.png");
        assert_eq!(links[2].text, "b.JPG");
        assert_eq!(scan(screen, 0..1, false).unwrap().len(), 1);
    }
}
