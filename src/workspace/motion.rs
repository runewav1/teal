//! Presentation-only pane movement. The workspace remains authoritative.

use std::time::{Duration, Instant};

use super::{ContentLayout, PaneId, PaneRect, RectPx};
use crate::config::window::{MAX_PANE_MOTION_MS, PaneAnimationSpeed, WindowConfig};
use crate::datastruct::split_tree::Direction;
use crate::renderer::animation::{Easing, Timeline, Tween, scale_edges};
use crate::session::Session;
use crate::terminal::render::RenderState;

pub fn swap_duration(config: &WindowConfig) -> Duration {
    motion_duration(
        config.pane_animation_speed,
        Duration::from_nanos(config.pane_swap_duration.duration),
        "TEAL_PANE_SWAP_MS",
    )
}

pub fn zoom_duration(config: &WindowConfig) -> Duration {
    motion_duration(
        config.pane_animation_speed,
        Duration::from_nanos(config.pane_zoom_duration.duration),
        "TEAL_PANE_ZOOM_MS",
    )
}

fn motion_duration(speed: PaneAnimationSpeed, configured: Duration, key: &str) -> Duration {
    let override_ms = std::env::var(key).ok().and_then(|value| value.parse().ok());
    resolve_duration(speed, configured, override_ms)
}

fn resolve_duration(
    speed: PaneAnimationSpeed,
    configured: Duration,
    override_ms: Option<u64>,
) -> Duration {
    let max = Duration::from_millis(MAX_PANE_MOTION_MS);
    if let Some(ms) = override_ms
        && speed != PaneAnimationSpeed::Off
    {
        return Duration::from_millis(ms).min(max);
    }
    let configured = configured.min(max);
    let duration = match speed {
        PaneAnimationSpeed::Off => Duration::ZERO,
        PaneAnimationSpeed::Fast => configured * 2 / 3,
        PaneAnimationSpeed::Smooth => configured,
        PaneAnimationSpeed::Slow => configured * 3 / 2,
    };
    duration.min(max)
}

pub struct FontMotion {
    pub(crate) pane: PaneId,
    base_height: f32,
    grid: Tween<3>,
    pub(crate) timeline: Timeline,
}

pub(crate) struct FontSample {
    pub(crate) height: f32,
    pub(crate) scale: f32,
    pub(crate) origin: [f32; 2],
}

impl FontMotion {
    pub(crate) fn new(
        pane: PaneId,
        from_height: f32,
        to_height: u32,
        base_height: u32,
        origins: [[f32; 2]; 2],
        started: Instant,
        duration: Duration,
    ) -> Option<Self> {
        let [[x0, y0], [x1, y1]] = origins;
        let from = [f64::from(from_height), f64::from(x0), f64::from(y0)];
        let to = [f64::from(to_height.max(1)), f64::from(x1), f64::from(y1)];
        if from == to {
            return None;
        }
        Some(Self {
            pane,
            base_height: base_height.max(1) as f32,
            grid: Tween::new(from, to),
            timeline: Timeline::new(started, duration)?,
        })
    }

    pub(crate) fn sample(&self, now: Instant) -> FontSample {
        let [height, x, y] = self
            .grid
            .sample(self.timeline.progress(now))
            .map(|v| v as f32);
        FontSample {
            height,
            scale: height / self.base_height,
            origin: [x, y],
        }
    }
}

pub struct LayoutMotion {
    pub(crate) target: ContentLayout,
    pub(crate) backing: ContentLayout,
    bounds: Vec<Tween<6>>,
    raised: Vec<bool>,
    pub(crate) timeline: Timeline,
}

pub(crate) struct SplitOrigin {
    pub(crate) pane: PaneId,
    pub(crate) source: PaneId,
    pub(crate) direction: Direction,
}

#[derive(Clone, Copy)]
pub(crate) struct PaneVisual {
    pub opacity: f32,
    pub float_mix: f32,
}

impl PaneVisual {
    pub(crate) fn settled(floating: bool) -> Self {
        Self {
            opacity: 1.0,
            float_mix: f32::from(u8::from(floating)),
        }
    }
}

impl LayoutMotion {
    #[cfg(test)]
    pub(crate) fn new(
        start: ContentLayout,
        target: ContentLayout,
        now: Instant,
        duration: Duration,
        splits: &[SplitOrigin],
    ) -> Option<Self> {
        let backing = start.clone();
        Self::retarget(start, target, now, duration, splits, &[], &backing)
    }

    pub(crate) fn retarget(
        start: ContentLayout,
        target: ContentLayout,
        now: Instant,
        duration: Duration,
        splits: &[SplitOrigin],
        visuals: &[(PaneId, PaneVisual)],
        previous_backing: &ContentLayout,
    ) -> Option<Self> {
        let timeline = Timeline::with_easing(now, duration, Easing::OutQuart)?;
        if start.content != target.content || start.tab_bar != target.tab_bar {
            return None;
        }
        let mut start = start;
        // A new tile starts at the outside edge of the tile being split.
        // Its moving edge then shares the source's moving edge throughout.
        for split in splits {
            if let Some(source) = start
                .panes
                .iter()
                .find(|pane| pane.id == split.source && !pane.floating)
            {
                let mut pane = *source;
                pane.id = split.pane;
                pane.rect = collapsed_edge(pane.rect, split.direction);
                start.panes.push(pane);
            }
        }
        let mut bounds = Vec::with_capacity(target.panes.len());
        let mut raised = Vec::with_capacity(target.panes.len());
        let mut backing = target.clone();
        let mut changed = false;
        // Pair endpoints once; each frame can walk the tracks in draw order.
        for (to, backing) in target.panes.iter().zip(&mut backing.panes) {
            if let Some(previous) = previous_backing.panes.iter().find(|pane| pane.id == to.id) {
                backing.rect.width = previous.rect.width;
                backing.rect.height = previous.rect.height;
            }
            let to_edges = rect_edges(to.rect);
            let from = start.panes.iter().find(|from| from.id == to.id);
            raised.push(from.is_some_and(|from| from.floating && !to.floating));
            let (from_edges, from_visual) = if let Some(from) = from {
                let visual = visuals
                    .iter()
                    .find(|(id, _)| *id == to.id)
                    .map_or_else(|| PaneVisual::settled(from.floating), |(_, visual)| *visual);
                (rect_edges(from.rect), visual)
            } else {
                (
                    scale_edges(to_edges, 0.95),
                    PaneVisual {
                        opacity: 0.0,
                        ..PaneVisual::settled(to.floating)
                    },
                )
            };
            let track = |[x, y, right, bottom]: [f64; 4], visual: PaneVisual| {
                [
                    x,
                    y,
                    right,
                    bottom,
                    f64::from(visual.opacity),
                    f64::from(visual.float_mix),
                ]
            };
            let from = track(from_edges, from_visual);
            let to = track(to_edges, PaneVisual::settled(to.floating));
            changed |= from != to;
            bounds.push(Tween::new(from, to));
        }
        changed.then_some(Self {
            target,
            backing,
            bounds,
            raised,
            timeline,
        })
    }

    pub(crate) fn sample(&self, now: Instant) -> ContentLayout {
        let mut layout = self.target.clone();
        self.sample_bounds(now, &mut layout);
        layout
    }

    /// Update a layout produced by this transition's `sample`, reusing storage.
    pub(crate) fn sample_bounds(&self, now: Instant, layout: &mut ContentLayout) {
        let progress = self.timeline.progress(now);
        for (pane, bounds) in layout.panes.iter_mut().zip(&self.bounds) {
            let [x, y, right, bottom, ..] = bounds.sample(progress);
            pane.rect = rect_from_edges([x, y, right, bottom]);
        }
    }

    pub(crate) fn visual(&self, index: usize, now: Instant) -> PaneVisual {
        let [.., opacity, float_mix] = self.bounds[index].sample(self.timeline.progress(now));
        PaneVisual {
            opacity: opacity as f32,
            float_mix: float_mix as f32,
        }
    }

    pub(crate) fn raised(&self, index: usize) -> bool {
        self.raised[index]
    }
}

/// The last render state of a pane whose session was closed.
pub(crate) struct ClosedPane {
    pub id: PaneId,
    /// Keep the last focus styling while the snapshot fades out.
    pub was_focused: bool,
    pub state: RenderState,
    pub generation: u64,
    pub font_size: Option<f32>,
    pub scroll_offset: u32,
}

impl ClosedPane {
    pub(crate) fn take(id: PaneId, session: &mut Session, was_focused: bool) -> Self {
        Self {
            id,
            was_focused,
            state: std::mem::take(session.render_state_mut()),
            generation: session.render_generation(),
            font_size: session.font_size_override(),
            scroll_offset: session.scroll_offset_px(),
        }
    }
}

pub(crate) struct PaneExit {
    pub pane: ClosedPane,
    pub layout: PaneRect,
    bounds: Tween<4>,
    opacity: Tween<1>,
    pub float_mix: f32,
    pub timeline: Timeline,
}

impl PaneExit {
    /// A minimized or occluded window may never receive the final redraw.
    /// Release expired render states and wake once at the next expiration.
    pub(crate) fn expire(exits: &mut Vec<Self>, now: Instant) -> Option<Instant> {
        exits.retain(|exit| !exit.timeline.finished(now));
        exits.iter().map(|exit| exit.timeline.end()).min()
    }

    pub(crate) fn new(
        pane: ClosedPane,
        layout: PaneRect,
        from: RectPx,
        visual: PaneVisual,
        now: Instant,
        duration: Duration,
    ) -> Option<Self> {
        let from = rect_edges(from);
        Some(Self {
            pane,
            layout,
            bounds: Tween::new(from, scale_edges(from, 0.95)),
            opacity: Tween::new([f64::from(visual.opacity)], [0.0]),
            float_mix: visual.float_mix,
            timeline: Timeline::with_easing(now, duration.mul_f32(0.8), Easing::InOut)?,
        })
    }

    pub(crate) fn sample(&self, now: Instant) -> (RectPx, f32) {
        let progress = self.timeline.progress(now);
        (
            rect_from_edges(self.bounds.sample(progress)),
            self.opacity.sample(progress)[0] as f32,
        )
    }
}

fn collapsed_edge(mut rect: RectPx, direction: Direction) -> RectPx {
    match direction {
        Direction::Left => rect.width = 0,
        Direction::Right => {
            rect.x = rect.x.saturating_add(rect.width);
            rect.width = 0;
        }
        Direction::Up => rect.height = 0,
        Direction::Down => {
            rect.y = rect.y.saturating_add(rect.height);
            rect.height = 0;
        }
    }
    rect
}

fn rect_edges(rect: RectPx) -> [f64; 4] {
    [
        rect.x,
        rect.y,
        rect.x.saturating_add(rect.width),
        rect.y.saturating_add(rect.height),
    ]
    .map(f64::from)
}

fn rect_from_edges(edges: [f64; 4]) -> RectPx {
    let [x, y, right, bottom] = edges.map(|edge| edge.round() as u32);
    RectPx {
        x,
        y,
        width: right.saturating_sub(x),
        height: bottom.saturating_sub(y),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn closed_snapshots_expire_without_redrawing() {
        let now = Instant::now();
        let make_exit = |ms| {
            let layout = PaneRect {
                id: PaneId(1),
                rect: RectPx::default(),
                z: 0,
                floating: false,
            };
            let pane = ClosedPane {
                id: layout.id,
                was_focused: false,
                state: RenderState::default(),
                generation: 0,
                font_size: None,
                scroll_offset: 0,
            };
            PaneExit::new(
                pane,
                layout,
                layout.rect,
                PaneVisual::settled(false),
                now,
                Duration::from_millis(ms),
            )
            .unwrap()
        };
        let mut exits = vec![make_exit(200), make_exit(100)];
        let first = PaneExit::expire(&mut exits, now).unwrap();
        assert_eq!(exits.len(), 2);
        let last = PaneExit::expire(&mut exits, first).unwrap();
        assert_eq!(exits.len(), 1);
        assert_eq!(PaneExit::expire(&mut exits, last), None);
        assert!(exits.is_empty());
    }

    #[test]
    fn docking_preserves_the_current_geometry_and_blends_the_float_material() {
        let now = Instant::now();
        let duration = Duration::from_millis(180);
        let content = RectPx {
            width: 900,
            height: 600,
            ..RectPx::default()
        };
        let float = PaneRect {
            id: PaneId(1),
            rect: RectPx {
                x: 80,
                y: 60,
                width: 400,
                height: 300,
            },
            z: 1,
            floating: true,
        };
        let start = ContentLayout {
            content,
            panes: vec![float],
            tab_bar: None,
            dividers: Vec::new(),
        };
        let mut target = start.clone();
        target.panes[0] = PaneRect {
            rect: content,
            floating: false,
            z: 0,
            ..float
        };
        let motion = LayoutMotion::new(start, target, now, duration, &[]).unwrap();
        assert_eq!(motion.sample(now).panes[0].rect, float.rect);
        assert_eq!(motion.backing.panes[0].rect.width, float.rect.width);
        assert!(motion.raised(0));
        assert_eq!(motion.visual(0, now).float_mix, 1.0);
        let mix = motion.visual(0, now + duration / 2).float_mix;
        assert!(mix > 0.0 && mix < 1.0);
        assert_eq!(motion.visual(0, now + duration).float_mix, 0.0);
    }

    #[test]
    fn speed_presets_scale_durations_and_respect_overrides() {
        use PaneAnimationSpeed::{Fast, Off, Slow, Smooth};

        let ms = Duration::from_millis;
        assert_eq!(resolve_duration(Smooth, ms(150), None), ms(150));
        assert_eq!(resolve_duration(Fast, ms(150), None), ms(100));
        assert_eq!(resolve_duration(Slow, ms(120), None), ms(180));
        assert_eq!(resolve_duration(Slow, ms(400), None), ms(500));
        assert_eq!(resolve_duration(Slow, Duration::ZERO, None), Duration::ZERO);
        assert_eq!(resolve_duration(Fast, ms(150), Some(250)), ms(250));
        assert_eq!(resolve_duration(Fast, ms(150), Some(900)), ms(500));
        assert_eq!(resolve_duration(Off, ms(150), Some(250)), Duration::ZERO);
    }

    #[test]
    fn tween_uses_both_edges_and_keeps_exact_endpoints() {
        let from = RectPx {
            x: 0,
            y: 0,
            width: 20,
            height: 100,
        };
        let to = RectPx {
            x: 20,
            y: 10,
            width: 80,
            height: 50,
        };
        let tween = Tween::new(rect_edges(from), rect_edges(to));
        assert_eq!(rect_from_edges(tween.sample(0.0)), from);
        assert_eq!(rect_from_edges(tween.sample(1.0)), to);
        assert_eq!(
            rect_from_edges(tween.sample(0.5)),
            RectPx {
                x: 10,
                y: 5,
                width: 50,
                height: 75
            }
        );
    }

    #[test]
    fn font_tween_retargets_from_its_current_visual_height() {
        let now = Instant::now();
        let duration = Duration::from_millis(120);
        let original = FontMotion::new(
            PaneId(1),
            16.0,
            20,
            16,
            [[2.0, 5.0], [6.0, 1.0]],
            now,
            duration,
        )
        .unwrap();
        let mid = now + duration / 2;
        let FontSample { height, origin, .. } = original.sample(mid);
        assert_eq!(original.sample(now).scale, 1.0);
        assert_eq!(original.sample(now + duration).scale, 1.25);
        assert!(height > 16.0 && height < 20.0);
        let reverse = FontMotion::new(
            PaneId(1),
            height,
            16,
            16,
            [origin, [2.0, 5.0]],
            mid,
            duration,
        )
        .unwrap();
        assert_eq!(reverse.sample(mid).height, height);
        assert_eq!(reverse.sample(mid).origin, origin);
        let settled = reverse.sample(mid + duration);
        assert_eq!(settled.origin, [2.0, 5.0]);
        assert_eq!(settled.scale, 1.0);
        assert!(
            FontMotion::new(PaneId(1), 16.0, 20, 16, [[0.0; 2]; 2], now, Duration::ZERO).is_none()
        );
    }

    #[test]
    fn swaps_sample_by_identity_and_can_reverse_midway() {
        let now = Instant::now();
        let duration = Duration::from_millis(150);
        let left = RectPx {
            width: 60,
            height: 100,
            ..RectPx::default()
        };
        let right = RectPx {
            x: 60,
            width: 40,
            height: 100,
            ..RectPx::default()
        };
        let a = super::super::PaneRect {
            id: PaneId(1),
            rect: left,
            z: 0,
            floating: false,
        };
        let b = super::super::PaneRect {
            id: PaneId(2),
            rect: right,
            z: 0,
            floating: false,
        };
        let from = ContentLayout {
            content: RectPx {
                width: 100,
                height: 100,
                ..RectPx::default()
            },
            panes: vec![a, b],
            tab_bar: None,
            dividers: Vec::new(),
        };
        let mut to = from.clone();
        to.panes = vec![
            super::super::PaneRect { rect: left, ..b },
            super::super::PaneRect { rect: right, ..a },
        ];
        let motion = LayoutMotion::new(from.clone(), to.clone(), now, duration, &[]).unwrap();
        let mut sampled = motion.sample(now);
        assert_eq!(sampled.panes[0], b);
        assert_eq!(motion.sample(now + duration), to);
        let mid = now + duration / 2;
        motion.sample_bounds(mid, &mut sampled);
        assert_eq!(sampled, motion.sample(mid));
        let reverse = LayoutMotion::new(sampled.clone(), from.clone(), mid, duration, &[]).unwrap();
        assert_eq!(reverse.sample(mid).panes[0], sampled.panes[1]);
        assert_eq!(reverse.sample(mid + duration), from);
    }

    #[test]
    fn split_edges_stay_joined_and_close_reclaims_the_sampled_space() {
        use super::super::PaneRect;

        let now = Instant::now();
        let duration = Duration::from_millis(150);
        let content = RectPx {
            x: 10,
            y: 20,
            width: 161,
            height: 141,
        };
        let source = PaneRect {
            id: PaneId(1),
            rect: content,
            z: 0,
            floating: false,
        };
        let from = ContentLayout {
            content,
            panes: vec![source],
            tab_bar: None,
            dividers: Vec::new(),
        };
        for direction in [
            Direction::Left,
            Direction::Right,
            Direction::Up,
            Direction::Down,
        ] {
            let horizontal = matches!(direction, Direction::Left | Direction::Right);
            let new_first = matches!(direction, Direction::Left | Direction::Up);
            let split_id = PaneId(2);
            let mut first = content;
            let mut second = content;
            if horizontal {
                first.width = content.width / 2;
                second.x += first.width;
                second.width -= first.width;
            } else {
                first.height = content.height / 2;
                second.y += first.height;
                second.height -= first.height;
            }
            let mut to = from.clone();
            let (old_rect, new_rect) = if new_first {
                (second, first)
            } else {
                (first, second)
            };
            to.panes[0].rect = old_rect;
            to.panes.push(PaneRect {
                id: split_id,
                rect: new_rect,
                ..source
            });

            let open = LayoutMotion::new(
                from.clone(),
                to.clone(),
                now,
                duration,
                &[SplitOrigin {
                    pane: split_id,
                    source: source.id,
                    direction,
                }],
            )
            .unwrap();
            assert_eq!(open.sample(now).panes[0].rect, content);
            assert_eq!(open.backing.panes[0].rect.width, source.rect.width);
            assert_eq!(open.backing.panes[0].rect.height, source.rect.height);
            assert_eq!(open.backing.panes[1].rect, new_rect);
            assert_eq!(
                open.sample(now).panes[1].rect,
                collapsed_edge(content, direction)
            );
            assert_eq!(open.sample(now + duration), to);

            let mid = now + duration / 3;
            let sampled = open.sample(mid);
            let old = sampled.panes[0].rect;
            let new = sampled.panes[1].rect;
            let (leading, trailing) = if new_first { (new, old) } else { (old, new) };
            if horizontal {
                assert_eq!(leading.x + leading.width, trailing.x);
            } else {
                assert_eq!(leading.y + leading.height, trailing.y);
            }
            let close = LayoutMotion::new(sampled, from.clone(), mid, duration, &[]).unwrap();
            assert_eq!(
                close.sample(mid).panes,
                vec![PaneRect {
                    rect: old,
                    ..source
                }]
            );
            assert_eq!(close.sample(mid + duration), from);
        }
    }
}
