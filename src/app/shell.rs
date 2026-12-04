//! The top-edge shell hosts a view without participating in the terminal layout.

use std::time::{Duration, Instant};

use crate::config::Colors;
use crate::renderer::animation::{Easing, Presence, Presentation};
use crate::renderer::{IslandLayout, ShellLayer, ShellPanel, SurfaceRect, island_layout};

#[derive(Default)]
pub(super) struct IslandHost {
    presence: Presence,
}

impl IslandHost {
    pub(super) fn show(&mut self, shown: bool, now: Instant, animated: bool) {
        let (duration, easing) = if shown {
            (280, [0.22, 1.0, 0.36, 1.0])
        } else {
            (200, [0.25, 1.0, 0.5, 1.0])
        };
        let duration = if animated {
            Duration::from_millis(duration)
        } else {
            Duration::ZERO
        };
        self.presence
            .set(shown, now, duration, Easing::CubicBezier(easing));
    }

    pub(super) fn active(&self) -> bool {
        self.presence.shown()
    }

    pub(super) fn finished_exit(&self, now: Instant) -> bool {
        !self.active() && self.presence.sample(now) == 0.0
    }

    pub(super) fn next_frame(&self, now: Instant, interval: Duration) -> Option<Instant> {
        self.presence.next_frame(now, interval)
    }

    pub(super) fn finish_motion(&mut self) {
        self.presence.finish();
    }

    pub(super) fn frame(
        &self,
        anchor: SurfaceRect,
        width: u32,
        height: u32,
        scale: f32,
        now: Instant,
    ) -> Option<IslandFrame> {
        let progress = self.presence.sample(now) as f32;
        if progress == 0.0 || anchor.is_empty() {
            return None;
        }
        let radius = 18.0 * scale;
        let layout = island_layout(anchor, width, height, (24.0 * scale).round() as u32, radius);
        let shown = layout.rect.height as f32 * progress;
        let offset = shown - layout.rect.height as f32;
        let visible = layout.rect.translated([0.0, offset]).intersection(anchor);
        Some(IslandFrame {
            anchor,
            layout,
            offset,
            visible,
            shoulder_center: shown.min(radius) - offset,
        })
    }
}

pub(super) struct IslandFrame {
    anchor: SurfaceRect,
    layout: IslandLayout,
    offset: f32,
    pub visible: SurfaceRect,
    shoulder_center: f32,
}

impl IslandFrame {
    pub(super) fn rect(&self) -> SurfaceRect {
        self.layout.rect
    }

    /// Paint with the animated silhouette while the view's layout stays fixed.
    pub(super) fn material(&self, color: [u8; 3], opacity: f32, clip: SurfaceRect) -> ShellPanel {
        ShellPanel::solid(ShellLayer::Island, self.rect(), 0.0, color, opacity)
            .with_radii(self.layout.radii)
            .with_presentation(Presentation {
                translation: [0.0, self.offset],
                opacity: 1.0,
            })
            .with_shoulders(self.layout.radii[2], self.shoulder_center)
            .with_clip(clip.intersection(self.anchor))
    }
}

pub(super) struct ShellColors {
    pub panel: [u8; 3],
    pub input: [u8; 3],
    pub text: [u8; 3],
    pub muted: [u8; 3],
    pub divider: [u8; 3],
    pub selected: [u8; 3],
}

impl From<&Colors> for ShellColors {
    fn from(colors: &Colors) -> Self {
        let bg = colors.background;
        let fg = colors.foreground;
        let background = [bg.r, bg.g, bg.b];
        let text = [fg.r, fg.g, fg.b];
        let tone = |factor: f32| {
            std::array::from_fn(|i| {
                let bg = f32::from(background[i]);
                (bg + (f32::from(text[i]) - bg) * factor).round() as u8
            })
        };
        Self {
            panel: tone(0.10),
            input: tone(0.04),
            text,
            muted: tone(0.67),
            divider: tone(0.22),
            selected: tone(0.20),
        }
    }
}

#[test]
fn island_stays_attached_to_the_top_while_revealing_and_retracting() {
    let now = Instant::now();
    let viewport = SurfaceRect {
        width: 960,
        height: 600,
        ..SurfaceRect::default()
    };
    let mut host = IslandHost::default();
    host.show(true, now, true);
    assert!(host.frame(viewport, 560, 120, 1.0, now).is_none());
    let mid = now + Duration::from_millis(60);
    let opened = host.frame(viewport, 560, 120, 1.0, mid).unwrap();
    assert_eq!(opened.visible.y, 0);
    assert_eq!(opened.visible.width, 560);
    assert!(opened.visible.height > 0 && opened.visible.height < 120);
    assert_eq!(opened.rect().height, 120);
    host.show(false, mid, true);
    let reversed = host.frame(viewport, 560, 120, 1.0, mid).unwrap();
    assert_eq!(reversed.visible, opened.visible);
    assert!(host.finished_exit(mid + Duration::from_millis(200)));
}
