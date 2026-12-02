//! Presentation-only pane movement. The workspace remains authoritative.

use std::time::{Duration, Instant};

use super::{ContentLayout, PaneId, RectPx};
use crate::config::window::{MAX_PANE_MOTION_MS, PaneAnimationSpeed, WindowConfig};
use crate::renderer::animation::{Timeline, Tween};

pub fn swap_duration(config: &WindowConfig) -> Duration {
    motion_duration(
        config.pane_animation_speed,
        Duration::from_nanos(config.pane_swap_duration.duration),
        "MINA_PANE_SWAP_MS",
    )
}

pub fn zoom_duration(config: &WindowConfig) -> Duration {
    motion_duration(
        config.pane_animation_speed,
        Duration::from_nanos(config.pane_zoom_duration.duration),
        "MINA_PANE_ZOOM_MS",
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
    bounds: Vec<Tween<4>>,
    pub(crate) timeline: Timeline,
}

impl LayoutMotion {
    pub(crate) fn new(
        start: ContentLayout,
        target: ContentLayout,
        now: Instant,
        duration: Duration,
    ) -> Option<Self> {
        let timeline = Timeline::new(now, duration)?;
        if start.content != target.content
            || start.tab_bar != target.tab_bar
            || start.panes.len() != target.panes.len()
            || start == target
        {
            return None;
        }
        let mut bounds = Vec::with_capacity(target.panes.len());
        // Pair endpoints once; each frame can walk the tracks in draw order.
        for to in &target.panes {
            let from = start
                .panes
                .iter()
                .find(|from| from.id == to.id && from.floating == to.floating)?;
            bounds.push(Tween::new(rect_edges(from.rect), rect_edges(to.rect)));
        }
        Some(Self {
            target,
            bounds,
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
            pane.rect = rect_from_edges(bounds.sample(progress));
        }
    }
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
        width: right.saturating_sub(x).max(1),
        height: bottom.saturating_sub(y).max(1),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
        let motion = LayoutMotion::new(from.clone(), to.clone(), now, duration).unwrap();
        let mut sampled = motion.sample(now);
        assert_eq!(sampled.panes[0], b);
        assert_eq!(motion.sample(now + duration), to);
        let mid = now + duration / 2;
        motion.sample_bounds(mid, &mut sampled);
        assert_eq!(sampled, motion.sample(mid));
        let reverse = LayoutMotion::new(sampled.clone(), from.clone(), mid, duration).unwrap();
        assert_eq!(reverse.sample(mid).panes[0], sampled.panes[1]);
        assert_eq!(reverse.sample(mid + duration), from);
    }
}
