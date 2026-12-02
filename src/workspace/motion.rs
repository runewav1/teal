//! Presentation-only pane movement. The workspace remains authoritative.

use std::time::{Duration, Instant};

use super::{ContentLayout, PaneId, RectPx};

pub fn swap_duration(configured: crate::config::value::Duration) -> Duration {
    duration_override("MINA_PANE_SWAP_MS", configured)
}

pub fn zoom_duration(configured: crate::config::value::Duration) -> Duration {
    duration_override("MINA_PANE_ZOOM_MS", configured)
}

fn duration_override(key: &str, configured: crate::config::value::Duration) -> Duration {
    let max = Duration::from_millis(crate::config::window::MAX_PANE_MOTION_MS);
    std::env::var(key)
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .map_or_else(
            || Duration::from_nanos(configured.duration),
            Duration::from_millis,
        )
        .min(max)
}

fn ease_out(now: Instant, started: Instant, duration: Duration) -> f64 {
    let linear =
        (now.saturating_duration_since(started).as_secs_f64() / duration.as_secs_f64()).min(1.0);
    1.0 - (1.0 - linear).powi(3)
}

pub struct FontMotion {
    pub(crate) pane: PaneId,
    from_height: f32,
    to_height: f32,
    base_height: f32,
    origins: [[f32; 2]; 2],
    started: Instant,
    duration: Duration,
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
        let to_height = to_height.max(1) as f32;
        (!duration.is_zero() && (from_height != to_height || origins[0] != origins[1])).then_some(
            Self {
                pane,
                from_height,
                to_height,
                base_height: base_height.max(1) as f32,
                origins,
                started,
                duration,
            },
        )
    }

    pub(crate) fn finished(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.started) >= self.duration
    }

    pub(crate) fn height(&self, now: Instant) -> f32 {
        let t = ease_out(now, self.started, self.duration) as f32;
        (self.to_height - self.from_height).mul_add(t, self.from_height)
    }

    pub(crate) fn scale(&self, now: Instant) -> f32 {
        self.height(now) / self.base_height
    }

    pub(crate) fn origin(&self, now: Instant) -> [f32; 2] {
        let t = ease_out(now, self.started, self.duration) as f32;
        let [from, to] = self.origins;
        std::array::from_fn(|axis| (to[axis] - from[axis]).mul_add(t, from[axis]))
    }
}

pub struct LayoutMotion {
    start: ContentLayout,
    pub(crate) target: ContentLayout,
    started: Instant,
    duration: Duration,
}

impl LayoutMotion {
    pub(crate) fn new(
        start: ContentLayout,
        target: ContentLayout,
        now: Instant,
        duration: Duration,
    ) -> Option<Self> {
        if duration.is_zero()
            || start.content != target.content
            || start.tab_bar != target.tab_bar
            || start.panes.len() != target.panes.len()
            || !target.panes.iter().all(|to| {
                start
                    .panes
                    .iter()
                    .any(|from| from.id == to.id && from.floating == to.floating)
            })
            || start == target
        {
            return None;
        }
        Some(Self {
            start,
            target,
            started: now,
            duration,
        })
    }

    pub(crate) fn finished(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.started) >= self.duration
    }

    pub(crate) fn sample(&self, now: Instant) -> ContentLayout {
        let progress = ease_out(now, self.started, self.duration);
        let mut layout = self.target.clone();
        for pane in &mut layout.panes {
            let from = self
                .start
                .panes
                .iter()
                .find(|from| from.id == pane.id)
                .expect("motion endpoints have identical pane identities");
            pane.rect = tween_rect(from.rect, pane.rect, progress);
        }
        layout
    }
}

fn tween_rect(from: RectPx, to: RectPx, t: f64) -> RectPx {
    let lerp =
        |a: u32, b: u32| f64::mul_add(f64::from(b) - f64::from(a), t, f64::from(a)).round() as u32;
    let x = lerp(from.x, to.x);
    let y = lerp(from.y, to.y);
    let right = lerp(
        from.x.saturating_add(from.width),
        to.x.saturating_add(to.width),
    );
    let bottom = lerp(
        from.y.saturating_add(from.height),
        to.y.saturating_add(to.height),
    );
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
        assert_eq!(tween_rect(from, to, 0.0), from);
        assert_eq!(tween_rect(from, to, 1.0), to);
        assert_eq!(
            tween_rect(from, to, 0.5),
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
        let height = original.height(mid);
        assert_eq!(original.scale(now), 1.0);
        assert_eq!(original.scale(now + duration), 1.25);
        assert!(height > 16.0 && height < 20.0);
        let origin = original.origin(mid);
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
        assert_eq!(reverse.height(mid), height);
        assert_eq!(reverse.origin(mid), origin);
        assert_eq!(reverse.origin(mid + duration), [2.0, 5.0]);
        assert_eq!(reverse.scale(mid + duration), 1.0);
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
        assert_eq!(motion.sample(now).panes[0], b);
        assert_eq!(motion.sample(now + duration), to);
        let mid = now + duration / 2;
        let sampled = motion.sample(mid);
        let reverse = LayoutMotion::new(sampled.clone(), from.clone(), mid, duration).unwrap();
        assert_eq!(reverse.sample(mid).panes[0], sampled.panes[1]);
        assert_eq!(reverse.sample(mid + duration), from);
    }
}
