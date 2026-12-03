use anyhow::Result;
use winit::dpi::{PhysicalPosition, PhysicalSize};
use winit::event::{Ime, KeyEvent};
use winit::keyboard::{Key, ModifiersState, NamedKey};
use winit::window::{CursorIcon, Theme, Window};

use crate::input::clipboard;
use crate::input::shell_text::TextInput;
use crate::renderer::{
    Renderer, ShellFrame, ShellItem, ShellLayer, ShellLineLayout, ShellPanel, ShellText,
    SurfaceRect, TextAlign, island_layout,
};

const QUIT: &str = "Quit";
const SEARCH: &str = "Search commands";
const LAYER: ShellLayer = ShellLayer::Island;

#[derive(Default)]
pub(super) struct Palette {
    input: TextInput,
    presented: Option<Presented>,
    scroll_x: f32,
    pointer_down: Option<Hit>,
}

struct Presented {
    island: SurfaceRect,
    search: SurfaceRect,
    quit_row: Option<SurfaceRect>,
    line: ShellLineLayout,
    text_x: f32,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Hit {
    Search,
    Quit,
    Inside,
    Outside,
}

#[derive(PartialEq, Eq)]
pub(super) enum Outcome {
    Stay,
    Dismiss,
    Quit,
}

impl Palette {
    fn matches(&self) -> bool {
        // Filter the visible query, but don't activate it until the IME commits.
        query_matches(&self.input.view().text)
    }

    pub(super) fn key(
        &mut self,
        renderer: &mut Renderer,
        event: &KeyEvent,
        mods: ModifiersState,
        toggle: bool,
    ) -> Result<Outcome> {
        let composing = self.input.view().preedit.is_some();
        if !composing && toggle {
            return Ok(Outcome::Dismiss);
        }
        // A held Enter can repeat after an IME commit. Require a fresh press.
        if !composing && !event.repeat {
            match event.logical_key {
                Key::Named(NamedKey::Escape) => return Ok(Outcome::Dismiss),
                Key::Named(NamedKey::Enter) if self.matches() => return Ok(Outcome::Quit),
                _ => {}
            }
            let shortcut = mods.control_key() || mods.super_key();
            if shortcut
                && !mods.alt_key()
                && let Key::Character(ch) = event.logical_key.as_ref()
            {
                if ch.eq_ignore_ascii_case("v") {
                    if let Ok(text) = clipboard::read_text() {
                        self.input.insert(&text);
                    }
                    return Ok(Outcome::Stay);
                }
                if ch.eq_ignore_ascii_case("c") || ch.eq_ignore_ascii_case("x") {
                    let selected = self.input.selected_text();
                    if !selected.is_empty()
                        && clipboard::write_text(selected).is_ok()
                        && ch.eq_ignore_ascii_case("x")
                    {
                        self.input.delete_selection();
                    }
                    return Ok(Outcome::Stay);
                }
            }
        }
        let line = {
            let view = self.input.view();
            renderer.layout_shell_text(&ShellText::ui(LAYER, &view.text, [0.0; 2], [255; 4]))?
        };
        self.input.key(event, mods, &line);
        Ok(Outcome::Stay)
    }

    pub(super) fn ime(&mut self, event: &Ime) {
        self.input.ime(event);
    }

    pub(super) fn blur(&mut self) {
        self.input.blur();
        self.pointer_down = None;
    }

    fn hit(&self, position: PhysicalPosition<f64>) -> Hit {
        let Some(layout) = &self.presented else {
            return Hit::Inside;
        };
        if contains(layout.search, position) {
            Hit::Search
        } else if layout.quit_row.is_some_and(|row| contains(row, position)) && self.matches() {
            Hit::Quit
        } else if contains(layout.island, position) {
            Hit::Inside
        } else {
            Hit::Outside
        }
    }

    pub(super) fn cursor(&self, position: PhysicalPosition<f64>) -> CursorIcon {
        match self.hit(position) {
            Hit::Search => CursorIcon::Text,
            Hit::Quit => CursorIcon::Pointer,
            _ => CursorIcon::Default,
        }
    }

    pub(super) fn pointer_move(&mut self, position: PhysicalPosition<f64>) -> bool {
        self.pointer_down == Some(Hit::Search)
            && self.input.view().preedit.is_none()
            && self.place_caret(position, true)
    }

    pub(super) fn pointer_button(
        &mut self,
        position: PhysicalPosition<f64>,
        pressed: bool,
        extend: bool,
    ) -> Outcome {
        let hit = self.hit(position);
        if self.input.view().preedit.is_some() {
            self.pointer_down = None;
            return Outcome::Stay;
        }
        if pressed {
            if hit == Hit::Outside {
                return Outcome::Dismiss;
            }
            self.pointer_down = Some(hit);
            if hit == Hit::Search {
                self.place_caret(position, extend);
            }
        } else if self.pointer_down.take() == Some(Hit::Quit) && hit == Hit::Quit {
            return Outcome::Quit;
        }
        Outcome::Stay
    }

    fn place_caret(&mut self, position: PhysicalPosition<f64>, extend: bool) -> bool {
        if let Some(layout) = &self.presented {
            let caret = layout.line.hit_test(position.x as f32 - layout.text_x);
            self.input.set_caret(caret, extend);
            return true;
        }
        false
    }

    pub(super) fn draw(
        &mut self,
        renderer: &mut Renderer,
        window: &Window,
        size: PhysicalSize<u32>,
        draw: impl FnOnce(&mut Renderer, ShellFrame<'_>) -> Result<()>,
    ) -> Result<()> {
        let scale = window.scale_factor() as f32;
        let px = |value: f32| (value * scale).round().max(1.0) as u32;
        let view = self.input.view();
        let matches = query_matches(&view.text);
        let light = window.theme() == Some(Theme::Light);
        let (surface, ink, muted, highlight, accent) = if light {
            (
                [246, 249, 248],
                [26, 37, 36],
                [74, 91, 89],
                [191, 221, 216],
                [13, 107, 96],
            )
        } else {
            (
                [23, 30, 31],
                [233, 241, 239],
                [166, 188, 185],
                [47, 72, 69],
                [126, 222, 203],
            )
        };
        let rgba = |[r, g, b]: [u8; 3]| [r, g, b, 255];
        let label = |text, anchor, color| ShellText::ui(LAYER, text, anchor, rgba(color));
        let line = renderer.layout_shell_text(&label(&view.text, [0.0; 2], ink))?;
        let line_height = (line.ascent + line.descent).ceil() as u32;
        let field_height = line_height + px(22.0);
        let row_height = line_height + px(14.0);
        let inset = px(8.0);
        let layout = island_layout(
            SurfaceRect {
                width: size.width,
                height: size.height,
                ..SurfaceRect::default()
            },
            px(480.0),
            field_height + row_height + inset * 2,
            inset,
            px(12.0) as f32,
        );
        let island = layout.rect;
        let search = SurfaceRect {
            x: island.x + inset,
            y: island.y,
            width: island.width.saturating_sub(inset * 2),
            height: field_height,
        }
        .intersection(island);
        let result = SurfaceRect {
            y: island.y + field_height + inset,
            height: row_height,
            ..search
        }
        .intersection(island);
        let pad = px(10.0);
        let clip = SurfaceRect {
            x: search.x + pad,
            width: search.width.saturating_sub(2 * pad),
            ..search
        }
        .intersection(search);
        let baseline = search.y as f32 + (field_height - line_height) as f32 * 0.5 + line.ascent;
        let caret = view.caret.and_then(|caret| line.caret_x(caret));
        let width = clip.width.saturating_sub(1) as f32;
        self.scroll_x = self.scroll_x.min((line.advance - width).max(0.0));
        if let Some(x) = caret {
            self.scroll_x = self.scroll_x.clamp((x - width).max(0.0), x.max(0.0));
        }
        let text_x = clip.x as f32 - self.scroll_x;
        let mut items = vec![ShellItem::Panel(
            ShellPanel::solid(LAYER, island, 0.0, surface, 0.91)
                .with_radii(layout.radii)
                .with_backdrop_blur(px(18.0) as f32)
                .with_border(muted, 0.25, px(1.0) as f32),
        )];
        let mut mark = |start: f32, end: f32, y: f32, height: u32, color| {
            let left = (text_x + start)
                .round()
                .clamp(clip.x as f32, (clip.x + clip.width) as f32) as u32;
            let right = (text_x + end)
                .round()
                .clamp(left as f32, (clip.x + clip.width) as f32) as u32;
            let rect = SurfaceRect {
                x: left,
                y: y.max(0.0).round() as u32,
                width: right - left,
                height,
            };
            items.push(ShellItem::Panel(
                ShellPanel::solid(LAYER, rect, 0.0, color, 1.0).with_clip(clip),
            ));
        };
        for span in line.selection_spans(view.selection) {
            mark(
                span.start,
                span.end,
                baseline - line.ascent,
                line_height,
                highlight,
            );
        }
        if let Some(range) = view.preedit {
            for span in line.selection_spans(range) {
                mark(
                    span.start,
                    span.end,
                    baseline + line.descent - 1.0,
                    px(1.0),
                    accent,
                );
            }
        }
        if let Some(x) = caret {
            mark(
                x,
                x + px(1.0) as f32,
                baseline - line.ascent,
                line_height,
                accent,
            );
        }
        let empty = view.text.is_empty();
        let mut query = label(
            if empty { SEARCH } else { &view.text },
            [text_x + if empty { px(5.0) as f32 } else { 0.0 }, baseline],
            if empty { muted } else { ink },
        );
        query.clip = Some(clip);
        items.push(ShellItem::Text(query));
        if !result.is_empty() {
            if matches {
                items.push(ShellItem::Panel(ShellPanel::solid(
                    LAYER,
                    result,
                    px(6.0) as f32,
                    highlight,
                    1.0,
                )));
            }
            let baseline = result.y as f32 + (row_height - line_height) as f32 * 0.5 + line.ascent;
            let mut row = label(
                if matches {
                    QUIT
                } else {
                    "No matching commands"
                },
                [(result.x + pad) as f32, baseline],
                if matches { ink } else { muted },
            );
            row.bold = matches;
            row.clip = Some(result);
            items.push(ShellItem::Text(row));
            if matches && result.width >= px(160.0).max(8 * line_height) {
                let mut enter = label(
                    "Enter",
                    [(result.x + result.width - pad) as f32, baseline],
                    muted,
                );
                enter.clip = Some(result);
                enter.align = TextAlign::Right;
                items.push(ShellItem::Text(enter));
            }
        }
        draw(renderer, ShellFrame::new(&items))?;
        if let Some(x) = caret {
            window.set_ime_cursor_area(
                PhysicalPosition::new(
                    (text_x + x).clamp(clip.x as f32, (clip.x + clip.width) as f32),
                    (baseline - line.ascent).max(0.0),
                ),
                PhysicalSize::new(px(1.0), line_height),
            );
        }
        self.presented = Some(Presented {
            island,
            search,
            quit_row: matches.then_some(result),
            line,
            text_x,
        });
        Ok(())
    }
}

fn query_matches(query: &str) -> bool {
    let query = query.trim().as_bytes();
    query.is_empty()
        || QUIT
            .as_bytes()
            .windows(query.len())
            .any(|part| part.eq_ignore_ascii_case(query))
}

fn contains(rect: SurfaceRect, position: PhysicalPosition<f64>) -> bool {
    position.x >= f64::from(rect.x)
        && position.y >= f64::from(rect.y)
        && position.x < f64::from(rect.x + rect.width)
        && position.y < f64::from(rect.y + rect.height)
}
