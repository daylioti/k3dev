//! The flow dots: a layer of its own over the window, so a frame that only
//! moves them repaints a few hundred small quads instead of the whole window
//! (the workspace under it is a cached view, replayed as it was).
//!
//! Each paint of the map leaves a `DotPlan`: the busy curves and what the
//! dots must not cover. Drawn on top of everything, the dots stay off cards,
//! labels and floating panels instead of passing under them.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::{Duration, Instant};

use gpui::{
    canvas, point, prelude::*, px, quad, size, BorderStyle, Bounds, ContentMask, Context, Pixels,
    Rgba, Window,
};

use crate::desktop::service_map::scene::{Curve, Pt, Rect};

/// Repaint interval of the dots
const DOT_FRAME: Duration = Duration::from_millis(33);
/// The interval under software rendering, where every frame rasterises the
/// whole window on the CPU: half the rate, at half the cost
const SOFTWARE_DOT_FRAME: Duration = Duration::from_millis(66);
/// Dots travel this many screen pixels a second
const DOT_SPEED: f32 = 70.;
/// Dots fade in and out over this distance at the ends of a curve
const FADE: f32 = 18.;

/// One busy curve, as a polyline with the distance along it at each point
pub struct Lane {
    points: Vec<Pt>,
    lengths: Vec<f32>,
    spacing: f32,
    offset: f32,
    radius: f32,
    color: Rgba,
}

impl Lane {
    /// Dots `spacing` apart along `curve`; None for a curve too short to show
    /// them. `seed` keeps neighbouring curves from moving in step.
    pub fn new(curve: &Curve, spacing: f32, radius: f32, color: Rgba, seed: usize) -> Option<Self> {
        let points = curve.samples(24);
        let mut lengths = Vec::with_capacity(points.len());
        let mut total = 0.0f32;
        lengths.push(0.0);
        for w in points.windows(2) {
            total += (w[1].0 - w[0].0).hypot(w[1].1 - w[0].1);
            lengths.push(total);
        }
        (total >= 24.0).then_some(Self {
            points,
            lengths,
            spacing,
            offset: seed as f32 * 37.0,
            radius,
            color,
        })
    }

    fn total(&self) -> f32 {
        self.lengths.last().copied().unwrap_or(0.0)
    }

    /// Where the dots are at `clock` seconds: (centre, opacity)
    fn dots(&self, clock: f32, out: &mut Vec<(Pt, f32)>) {
        let total = self.total();
        let mut d = (clock * DOT_SPEED + self.offset).rem_euclid(self.spacing);
        let mut k = 0;
        while d < total {
            while k + 2 < self.lengths.len() && self.lengths[k + 1] < d {
                k += 1;
            }
            let span = (self.lengths[k + 1] - self.lengths[k]).max(1e-3);
            let f = (d - self.lengths[k]) / span;
            let (a, b) = (self.points[k], self.points[k + 1]);
            let fade = (d / FADE).min((total - d) / FADE).clamp(0.0, 1.0);
            out.push(((a.0 + (b.0 - a.0) * f, a.1 + (b.1 - a.1) * f), fade));
            d += self.spacing;
        }
    }
}

/// What the next dot frames draw, as left by the last paint of the map
#[derive(Default)]
pub struct DotPlan {
    /// The map area in the window; None while no dots run
    pub area: Option<Bounds<Pixels>>,
    /// In map coordinates
    pub lanes: Vec<Lane>,
    /// Map-coordinate rects the dots stay off: cards, chips, box titles
    pub blocked: Vec<Rect>,
    /// Window-coordinate bounds of floating panels the dots stay off
    pub shields: Vec<Bounds<Pixels>>,
}

impl DotPlan {
    /// Nothing to draw until the map is painted again
    pub fn clear(&mut self) {
        self.area = None;
        self.lanes.clear();
        self.blocked.clear();
        self.shields.clear();
    }
}

pub type SharedPlan = Rc<RefCell<DotPlan>>;

/// An empty element filling its parent that keeps the dots off it. For
/// panels laid out by the element tree, whose bounds are only known once
/// it is laid out.
pub fn shield(plan: &SharedPlan) -> impl IntoElement {
    let plan = Rc::clone(plan);
    canvas(
        move |bounds, _, _| plan.borrow_mut().shields.push(bounds),
        |_, _, _, _| {},
    )
    .absolute()
    .top_0()
    .left_0()
    .size_full()
}

/// The dots layer. Its own repaints don't touch the workspace's cached frame.
pub struct FlowDots {
    plan: SharedPlan,
    frame: Duration,
    epoch: Instant,
    /// A repaint is already scheduled
    pending: Rc<Cell<bool>>,
}

impl FlowDots {
    pub fn new(plan: SharedPlan, software_rendering: bool) -> Self {
        Self {
            plan,
            frame: if software_rendering {
                SOFTWARE_DOT_FRAME
            } else {
                DOT_FRAME
            },
            epoch: Instant::now(),
            pending: Rc::new(Cell::new(false)),
        }
    }
}

impl Render for FlowDots {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let plan = Rc::clone(&self.plan);
        let pending = Rc::clone(&self.pending);
        let this = cx.entity().downgrade();
        let frame = self.frame;
        let clock = self.epoch.elapsed().as_secs_f32();
        // The plan is read when painting, after the map has painted this
        // frame: it is current then
        canvas(
            |_, _, _| {},
            move |_, (), window, cx| {
                let plan = plan.borrow();
                // No more frames until the map asks again
                let Some(area) = plan.area.filter(|_| !plan.lanes.is_empty()) else {
                    return;
                };
                paint(&plan, area, clock, window);
                if !pending.replace(true) {
                    cx.spawn(async move |cx| {
                        cx.background_executor().timer(frame).await;
                        pending.set(false);
                        let _ = this.update(cx, |_, cx| cx.notify());
                    })
                    .detach();
                }
            },
        )
        .absolute()
        .top_0()
        .left_0()
        .size_full()
    }
}

fn paint(plan: &DotPlan, area: Bounds<Pixels>, clock: f32, window: &mut Window) {
    let origin = area.origin;
    let (ox, oy) = (f32::from(origin.x), f32::from(origin.y));
    let blocked: Vec<Rect> = plan
        .blocked
        .iter()
        .copied()
        .chain(plan.shields.iter().map(|b| {
            Rect::new(
                f32::from(b.origin.x) - ox,
                f32::from(b.origin.y) - oy,
                f32::from(b.size.width),
                f32::from(b.size.height),
            )
        }))
        .collect();

    let mut dots = Vec::new();
    let mask = Some(ContentMask { bounds: area });
    // One layer: a single draw order for all the dots, instead of an overlap
    // search for each
    window.with_content_mask(mask, |window| {
        window.paint_layer(area, |window| {
            for lane in &plan.lanes {
                dots.clear();
                lane.dots(clock, &mut dots);
                let r = lane.radius;
                for &((x, y), fade) in &dots {
                    let dot = Rect::new(x - r, y - r, r * 2.0, r * 2.0);
                    if blocked.iter().any(|b| b.intersects(&dot)) {
                        continue;
                    }
                    let mut color = lane.color;
                    color.a *= fade;
                    window.paint_quad(quad(
                        Bounds::new(
                            point(origin.x + px(dot.x), origin.y + px(dot.y)),
                            size(px(dot.w), px(dot.h)),
                        ),
                        px(r),
                        color,
                        px(0.),
                        color,
                        BorderStyle::Solid,
                    ));
                }
            }
        })
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn straight(len: f32) -> Curve {
        Curve {
            p0: (0.0, 0.0),
            c1: (len / 3.0, 0.0),
            c2: (len * 2.0 / 3.0, 0.0),
            p3: (len, 0.0),
        }
    }

    #[test]
    fn dots_are_spaced_along_the_curve_and_move_with_the_clock() {
        let lane = Lane::new(&straight(300.0), 50.0, 2.0, gpui::rgb(0xffffff), 0).unwrap();
        let mut at_zero = Vec::new();
        lane.dots(0.0, &mut at_zero);
        assert_eq!(at_zero.len(), 6);
        assert!((at_zero[1].0 .0 - at_zero[0].0 .0 - 50.0).abs() < 0.5);
        // Faded in at the start, opaque in the middle
        assert_eq!(at_zero[0].1, 0.0);
        assert_eq!(at_zero[3].1, 1.0);

        let mut later = Vec::new();
        lane.dots(0.1, &mut later);
        assert!((later[0].0 .0 - (0.1 * DOT_SPEED)).abs() < 0.5);
    }

    #[test]
    fn a_short_curve_gets_no_dots() {
        assert!(Lane::new(&straight(10.0), 50.0, 2.0, gpui::rgb(0xffffff), 0).is_none());
    }
}
