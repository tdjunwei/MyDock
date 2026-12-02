//! Christmas: snow lying along the top of the dock.
//!
//! The snow is a height per column (every two points along the capsule) resting on the
//! capsule's top edge and curving down round its ends. It is drawn as a smooth, soft drift:
//! white on top with a bright crest, a cool blue shade underneath and a soft shadow on the
//! glass, with a few glints that twinkle.
//!
//! The pointer ploughs it like a soft brush: snow under it is swept aside (most right under
//! the pointer, less towards the brush's edge) and piles into a rounded bank ahead, which
//! slumps and spreads as real snow does; snow pushed past either end breaks off and falls
//! as powder. Ploughing throws up a little spray. Afterwards the bare stretch snows over
//! again, flakes settling onto it, and once all is at rest nothing runs.

use windows::core::Result;
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::UI::Composition::*;

use super::snow::{soft_flake, Rng};
use crate::comp::{self, color, v2, v3, Comp};

/// Snow lying undisturbed, and the most a bank can grow (points).
const DEPTH: f32 = 5.0;
const BANK: f32 = 14.0;
/// The plough brush's radius (points).
const BRUSH: f32 = 11.0;
/// Tumbling bits and spray at most at once.
const MAX_BITS: usize = 48;
/// Glints on the snow.
const GLINTS: usize = 10;

pub struct SnowCap {
    pub sprite: SpriteVisual,
    surface: CompositionDrawingSurface,
    /// Spray, powder, settling flakes and glints (above the dock's visuals), and when each
    /// passing bit goes.
    pub bits: ContainerVisual,
    live: Vec<(SpriteVisual, std::time::Instant, u64)>,
    flake: CompositionSurfaceBrush,
    /// Twinkling glints, and where along the snow each sits (column).
    glints: Vec<(SpriteVisual, usize)>,
    heights: Vec<f32>,
    /// Per column: the depth the snow settles back to (a little uneven, thinning towards the
    /// capsule's round ends), and how far the capsule's top edge drops there.
    rest: Vec<f32>,
    edge: Vec<f32>,
    /// Column spacing, width, and the room above the snow line for banks (pixels).
    step: f32,
    w: f32,
    room: f32,
    s: f32,
    /// The pointer's last x and when (capsule pixels), for its direction and speed.
    last: Option<(f32, std::time::Instant)>,
    last_spray: std::time::Instant,
    rng: Rng,
}

impl SnowCap {
    /// Snow for a capsule `w` pixels wide with round ends of `radius`; `bits` gets the spray
    /// and powder (drawn above the dock's icons).
    pub fn new(comp: &Comp, w: f32, radius: f32, s: f32, bits: ContainerVisual) -> Result<Self> {
        let room = (BANK * s + 4.0 * s).ceil();
        let surface = comp.surface(w.max(1.0), room + radius)?;
        let sprite = comp.sprite_with_surface(&surface)?;
        sprite.SetSize(v2(w, room + radius))?;
        // A soft shadow of the snow on the glass.
        let shadow = comp.compositor.CreateDropShadow()?;
        shadow.SetSourcePolicy(CompositionDropShadowSourcePolicy::InheritFromVisualContent)?;
        shadow.SetBlurRadius(5.0 * s)?;
        shadow.SetOpacity(0.32)?;
        shadow.SetOffset(v3(0.0, 1.5 * s, 0.0))?;
        shadow.SetColor(color(255, 20, 40, 80))?;
        sprite.SetShadow(&shadow)?;
        let flake_surface = soft_flake(comp, (16.0 * s).round()).ok_or_else(windows::core::Error::empty)?;
        let flake = comp.compositor.CreateSurfaceBrushWithSurface(&flake_surface)?;
        let step = (2.0 * s).max(1.0);
        let n = (w / step).ceil() as usize + 1;
        let mut rest = Vec::with_capacity(n);
        let mut edge = Vec::with_capacity(n);
        for k in 0..n {
            let x = (k as f32 * step).min(w);
            let d = x.min(w - x).max(0.0);
            let drop = if d < radius { radius - (radius * radius - (radius - d).powi(2)).max(0.0).sqrt() } else { 0.0 };
            // Thinner where the edge curves down; soft drifts along the top.
            let taper = (d / (radius * 1.3)).clamp(0.0, 1.0).powf(0.6);
            let drift = 0.80 + 0.12 * (k as f32 * 0.23).sin() + 0.08 * (k as f32 * 0.071 + 1.3).sin() + 0.05 * (k as f32 * 0.53 + 0.4).sin();
            rest.push(DEPTH * s * drift * taper);
            edge.push(drop);
        }
        let heights = rest.clone();
        let mut cap = SnowCap {
            sprite,
            surface,
            bits,
            live: Vec::new(),
            flake,
            glints: Vec::new(),
            heights,
            rest,
            edge,
            step,
            w,
            room,
            s,
            last: None,
            last_spray: std::time::Instant::now(),
            rng: Rng(0x2545_F491 ^ (w as u32)),
        };
        cap.make_glints(comp);
        cap.draw();
        Ok(cap)
    }

    /// Where it goes: over the capsule whose top edge is at (left, top).
    pub fn place(&self, left: f32, top: f32) {
        // Resting on the glass's rim, not floating above it.
        let y = top - self.room + 1.5 * self.s;
        let _ = self.sprite.SetOffset(v3(left, y, 0.0));
        let _ = self.bits.SetOffset(v3(left, y, 0.0));
    }

    pub fn width(&self) -> f32 {
        self.w
    }

    fn n(&self) -> usize {
        self.heights.len()
    }

    /// The column at x (capsule pixels), clamped.
    fn col(&self, x: f32) -> usize {
        ((x / self.step).round().max(0.0) as usize).min(self.n() - 1)
    }

    /// The snow's surface at column k (pixels from the sprite's top).
    fn surface_y(&self, k: usize) -> f32 {
        self.room + self.edge[k] - self.heights[k].max(0.0)
    }

    /// The pointer moved to `x` (capsule pixels; None = it left). True when the snow changed
    /// (call `step` from a timer until it returns false).
    pub fn plough(&mut self, comp: &Comp, x: Option<f32>) -> bool {
        let Some(x) = x else {
            self.last = None;
            return false;
        };
        let now = std::time::Instant::now();
        let (dir, speed) = match self.last {
            Some((lx, t)) => {
                let dt = now.duration_since(t).as_secs_f32().max(0.004);
                ((x - lx).signum() * ((x - lx).abs() >= 0.5) as i32 as f32, ((x - lx).abs() / dt / self.s).min(3000.0))
            }
            None => (0.0, 0.0),
        };
        self.last = Some((x, now));
        let s = self.s;
        let radius = BRUSH * s;
        let n = self.n();
        let (a, b) = (self.col(x - radius), self.col(x + radius));
        // Sweep: most snow right under the pointer, less towards the brush's rim.
        let mut moved = 0.0;
        for k in a..=b {
            let d = ((k as f32 * self.step) - x) / radius;
            let take = self.heights[k] * (1.0 - d * d).max(0.0).powf(0.6);
            self.heights[k] -= take;
            moved += take;
        }
        if moved <= 0.05 {
            return false;
        }
        // Pile it into a rounded bank just ahead (both sides when pressing straight down).
        let sides: &[(f32, f32)] = if dir == 0.0 { &[(-1.0, 0.5), (1.0, 0.5)] } else if dir > 0.0 { &[(1.0, 1.0)] } else { &[(-1.0, 1.0)] };
        for &(side, share) in sides {
            let centre = x + side * (radius + 4.0 * s);
            self.bank(comp, centre, side, moved * share);
        }
        // A little spray thrown up ahead, if the pointer moves briskly.
        if speed > 120.0 && now.duration_since(self.last_spray).as_millis() > 28 {
            self.last_spray = now;
            let k = self.col(x);
            let y = self.surface_y(k);
            let count = 1 + (speed / 700.0).min(3.0) as usize;
            for _ in 0..count {
                let vx = dir * (14.0 + self.rng.next() * 26.0) * s;
                let up = (8.0 + self.rng.next() * 12.0) * s;
                let ms = 380 + (self.rng.next() * 220.0) as u64;
                let size = (2.0 + self.rng.next() * 2.5) * s;
                self.throw(comp, x + dir * radius * 0.5, y, vx, -up, ms, size);
            }
        }
        let _ = n;
        self.draw();
        true
    }

    /// Heap `amount` into a bank centred at x, spread like a mound; what will not fit rolls on
    /// towards `side`, and off the end of the dock as powder.
    fn bank(&mut self, comp: &Comp, centre: f32, side: f32, mut amount: f32) {
        let s = self.s;
        let max = BANK * s;
        let spread = 7.0 * s;
        let mut c = centre;
        for _ in 0..12 {
            if amount <= 0.02 {
                return;
            }
            if c < -spread || c > self.w + spread {
                // Off the end: it breaks into powder.
                let at = if c < 0.0 { 0.0 } else { self.w };
                self.powder(comp, at, side, amount);
                return;
            }
            let (a, b) = (self.col(c - 2.0 * spread), self.col(c + 2.0 * spread));
            let weights: Vec<f32> = (a..=b).map(|k| (-(((k as f32 * self.step) - c) / spread).powi(2)).exp()).collect();
            let total: f32 = weights.iter().sum::<f32>().max(0.001);
            let mut left = 0.0;
            for (j, k) in (a..=b).enumerate() {
                let want = amount * weights[j] / total;
                let room = (max - self.heights[k]).max(0.0);
                let put = want.min(room);
                self.heights[k] += put;
                left += want - put;
            }
            amount = left;
            c += side * spread * 1.6;
        }
    }

    /// Snow pushed off the end of the dock: a clump that breaks into powder as it falls.
    fn powder(&mut self, comp: &Comp, x: f32, side: f32, amount: f32) {
        let s = self.s;
        let pieces = (2.0 + (amount / s).sqrt()).min(6.0) as usize;
        let k = self.col(x);
        let y = self.surface_y(k);
        for _ in 0..pieces {
            let vx = side * (6.0 + self.rng.next() * 16.0) * s;
            let size = (2.5 + self.rng.next() * 4.0) * s;
            let vy = (-3.0 + self.rng.next() * 4.0) * s;
            let ms = 600 + (self.rng.next() * 300.0) as u64;
            self.throw(comp, x, y, vx, vy, ms, size);
        }
    }

    /// Throw a bit of snow from (x, y) with velocity (vx, vy) (pixels in ~0.3 s); gravity
    /// pulls it down as it fades. Lives `ms`.
    #[allow(clippy::too_many_arguments)]
    fn throw(&mut self, comp: &Comp, x: f32, y: f32, vx: f32, vy: f32, ms: u64, size: f32) {
        if self.live.len() >= MAX_BITS {
            return;
        }
        let c = &comp.compositor;
        let built = (|| -> Result<SpriteVisual> {
            let bit = c.CreateSpriteVisual()?;
            bit.SetBrush(&self.flake)?;
            bit.SetSize(v2(size, size))?;
            let linear = c.CreateLinearEasingFunction()?;
            let path = c.CreateVector3KeyFrameAnimation()?;
            const STEPS: usize = 10;
            let g = 140.0 * self.s;
            for k in 0..=STEPS {
                let t = k as f32 / STEPS as f32;
                let secs = t * ms as f32 / 1000.0;
                let px = x - size / 2.0 + vx * secs / 0.3;
                let py = y - size / 2.0 + vy * secs / 0.3 + 0.5 * g * secs * secs * 4.0;
                path.InsertKeyFrameWithEasingFunction(t, v3(px, py, 0.0), &linear)?;
            }
            let span = windows::Foundation::TimeSpan::from(std::time::Duration::from_millis(ms));
            path.SetDuration(span)?;
            let fade = c.CreateScalarKeyFrameAnimation()?;
            fade.InsertKeyFrame(0.0, 0.95)?;
            fade.InsertKeyFrame(0.55, 0.8)?;
            fade.InsertKeyFrame(1.0, 0.0)?;
            fade.SetDuration(span)?;
            bit.SetOffset(v3(x, y, 0.0))?;
            self.bits.Children()?.InsertAtTop(&bit)?;
            bit.StartAnimation(windows::core::h!("Offset"), &path)?;
            bit.StartAnimation(windows::core::h!("Opacity"), &fade)?;
            Ok(bit)
        })();
        if let Ok(bit) = built {
            self.live.push((bit, std::time::Instant::now(), ms));
        }
    }

    /// One step of the snow settling: banks slump and spread, bare stretches snow over (a
    /// flake drifting down onto them now and then). False once all is back at rest: stop
    /// calling until the pointer ploughs again.
    pub fn step(&mut self, comp: &Comp) -> bool {
        let s = self.s;
        let n = self.n();
        let mut busy = false;
        // Slump: steep slopes even out (snow flows down its own sides).
        let old = self.heights.clone();
        for k in 1..n.saturating_sub(1) {
            let lap = old[k - 1] + old[k + 1] - 2.0 * old[k];
            let flow = 0.18 * lap;
            if flow.abs() > 0.01 * s {
                self.heights[k] += flow;
                busy = true;
            }
        }
        // Snowing over: bare places fill back towards their rest; banks melt down slowly.
        let mut bare = Vec::new();
        for k in 0..n {
            let (h, rest) = (self.heights[k], self.rest[k]);
            if h < rest - 0.05 {
                self.heights[k] = (h + 0.035 * s + (rest - h) * 0.012).min(rest);
                busy = true;
                if rest - h > 1.0 * s {
                    bare.push(k);
                }
            } else if h > rest + 0.05 {
                self.heights[k] = (h - 0.02 * s - (h - rest) * 0.004).max(rest);
                busy = true;
            }
        }
        // Now and then a flake settles onto a bare stretch, as if it snowed there.
        if !bare.is_empty() && self.rng.next() < 0.22 {
            let k = bare[(self.rng.next() * bare.len() as f32) as usize % bare.len()];
            let x = k as f32 * self.step;
            let y = self.surface_y(k);
            let size = (2.0 + self.rng.next() * 2.0) * s;
            let drift = (self.rng.next() - 0.5) * 10.0 * s;
            self.settle(comp, x, y, drift, size);
        }
        // Bits that have played out.
        let children = self.bits.Children().ok();
        self.live.retain(|(bit, t, ms)| {
            let keep = t.elapsed().as_millis() < *ms as u128 + 60;
            if !keep {
                if let Some(ch) = &children {
                    let _ = ch.Remove(bit);
                }
            }
            keep
        });
        busy |= !self.live.is_empty();
        self.draw();
        busy
    }

    /// A flake drifting down from above and settling on the snow at (x, y).
    fn settle(&mut self, comp: &Comp, x: f32, y: f32, drift: f32, size: f32) {
        if self.live.len() >= MAX_BITS {
            return;
        }
        let c = &comp.compositor;
        let ms = 900u64;
        let built = (|| -> Result<SpriteVisual> {
            let bit = c.CreateSpriteVisual()?;
            bit.SetBrush(&self.flake)?;
            bit.SetSize(v2(size, size))?;
            let ease = c.CreateCubicBezierEasingFunction(v2(0.3, 0.0), v2(0.6, 1.0))?;
            let path = c.CreateVector3KeyFrameAnimation()?;
            path.InsertKeyFrame(0.0, v3(x - drift - size / 2.0, y - 26.0 * self.s, 0.0))?;
            path.InsertKeyFrameWithEasingFunction(1.0, v3(x - size / 2.0, y - size / 2.0, 0.0), &ease)?;
            let span = windows::Foundation::TimeSpan::from(std::time::Duration::from_millis(ms));
            path.SetDuration(span)?;
            let fade = c.CreateScalarKeyFrameAnimation()?;
            fade.InsertKeyFrame(0.0, 0.0)?;
            fade.InsertKeyFrame(0.25, 0.9)?;
            fade.InsertKeyFrame(0.85, 0.9)?;
            fade.InsertKeyFrame(1.0, 0.0)?;
            fade.SetDuration(span)?;
            self.bits.Children()?.InsertAtTop(&bit)?;
            bit.StartAnimation(windows::core::h!("Offset"), &path)?;
            bit.StartAnimation(windows::core::h!("Opacity"), &fade)?;
            Ok(bit)
        })();
        if let Ok(bit) = built {
            self.live.push((bit, std::time::Instant::now(), ms));
        }
    }

    /// A few glints on the snow that twinkle on their own (compositor loops).
    fn make_glints(&mut self, comp: &Comp) {
        let c = &comp.compositor;
        let s = self.s;
        let n = self.n();
        for _ in 0..GLINTS {
            let k = 3 + (self.rng.next() * (n.saturating_sub(6)) as f32) as usize;
            let built = (|| -> Result<SpriteVisual> {
                let g = c.CreateSpriteVisual()?;
                g.SetBrush(&self.flake)?;
                let size = (2.5 + self.rng.next() * 2.0) * s;
                g.SetSize(v2(size, size))?;
                let twinkle = c.CreateScalarKeyFrameAnimation()?;
                twinkle.InsertKeyFrame(0.0, 0.0)?;
                twinkle.InsertKeyFrame(0.12, 1.0)?;
                twinkle.InsertKeyFrame(0.3, 0.0)?;
                twinkle.InsertKeyFrame(1.0, 0.0)?;
                twinkle.SetDuration(windows::Foundation::TimeSpan::from(std::time::Duration::from_secs_f32(2.5 + self.rng.next() * 4.0)))?;
                twinkle.SetDelayTime(windows::Foundation::TimeSpan::from(std::time::Duration::from_secs_f32(self.rng.next() * 4.0)))?;
                twinkle.SetIterationBehavior(AnimationIterationBehavior::Forever)?;
                g.SetOpacity(0.0)?;
                self.bits.Children()?.InsertAtTop(&g)?;
                g.StartAnimation(windows::core::h!("Opacity"), &twinkle)?;
                Ok(g)
            })();
            if let Ok(g) = built {
                self.glints.push((g, k));
            }
        }
    }

    /// Paint the drift and put the glints on its surface.
    fn draw(&self) {
        let (w, step, room, s) = (self.w, self.step, self.room, self.s);
        let n = self.n();
        // A light smoothing pass, so the outline is soft whatever the plough did.
        let mut h = self.heights.clone();
        for _ in 0..2 {
            let prev = h.clone();
            for k in 1..n.saturating_sub(1) {
                h[k] = (prev[k - 1] + 2.0 * prev[k] + prev[k + 1]) / 4.0;
            }
        }
        for (g, k) in &self.glints {
            let k = (*k).min(n - 1);
            let visible = h[k] > 2.0 * s;
            let _ = g.SetIsVisible(visible);
            let size = g.Size().map(|z| z.X).unwrap_or(3.0);
            let y = room + self.edge[k] - h[k] * 0.62;
            let _ = g.SetOffset(v3(k as f32 * step - size / 2.0, y - size / 2.0, 0.0));
        }
        let edge = self.edge.clone();
        let _ = comp::draw(&self.surface, |dc| unsafe {
            let Ok(factory) = dc.GetFactory() else { return };
            let x = |k: usize| (k as f32 * step).min(w);
            let base = |k: usize| room + edge[k];
            let top = |k: usize| (base(k) - h[k].max(0.0)).min(base(k));
            // The drift: a smooth curve through the column tops (quadratic Béziers through
            // the midpoints), back along the capsule's edge.
            let outline = |closed: bool| -> Option<ID2D1PathGeometry> {
                let path = factory.CreatePathGeometry().ok()?;
                let sink = path.Open().ok()?;
                let start = if closed { D2D_POINT_2F { x: 0.0, y: base(0) } } else { D2D_POINT_2F { x: 0.0, y: top(0) } };
                sink.BeginFigure(start, if closed { D2D1_FIGURE_BEGIN_FILLED } else { D2D1_FIGURE_BEGIN_HOLLOW });
                if closed {
                    sink.AddLine(D2D_POINT_2F { x: 0.0, y: top(0) });
                }
                for k in 1..n {
                    let mid = D2D_POINT_2F { x: (x(k - 1) + x(k)) / 2.0, y: (top(k - 1) + top(k)) / 2.0 };
                    sink.AddQuadraticBezier(&D2D1_QUADRATIC_BEZIER_SEGMENT { point1: D2D_POINT_2F { x: x(k - 1), y: top(k - 1) }, point2: mid });
                }
                sink.AddLine(D2D_POINT_2F { x: x(n - 1), y: top(n - 1) });
                if closed {
                    for k in (0..n).rev() {
                        sink.AddLine(D2D_POINT_2F { x: x(k), y: base(k) + 0.8 * s });
                    }
                    sink.EndFigure(D2D1_FIGURE_END_CLOSED);
                } else {
                    sink.EndFigure(D2D1_FIGURE_END_OPEN);
                }
                sink.Close().ok()?;
                Some(path)
            };
            let Some(body) = outline(true) else { return };
            let rt: &ID2D1RenderTarget = dc;
            let grad = |stops: &[(f32, D2D1_COLOR_F)], y0: f32, y1: f32| -> Option<ID2D1LinearGradientBrush> {
                let stops: Vec<D2D1_GRADIENT_STOP> = stops.iter().map(|(p, c)| D2D1_GRADIENT_STOP { position: *p, color: *c }).collect();
                let coll = rt.CreateGradientStopCollection(&stops, D2D1_GAMMA_2_2, D2D1_EXTEND_MODE_CLAMP).ok()?;
                let props = D2D1_LINEAR_GRADIENT_BRUSH_PROPERTIES { startPoint: D2D_POINT_2F { x: 0.0, y: y0 }, endPoint: D2D_POINT_2F { x: 0.0, y: y1 } };
                rt.CreateLinearGradientBrush(&props, None, &coll).ok()
            };
            let col = |r: f32, g: f32, b: f32, a: f32| D2D1_COLOR_F { r, g, b, a };
            // Body: bright white on top, a cool blue shade where it meets the glass.
            if let Some(b) = grad(&[(0.0, col(1.0, 1.0, 1.0, 1.0)), (0.55, col(0.97, 0.98, 1.0, 1.0)), (1.0, col(0.78, 0.85, 0.95, 1.0))], room - BANK * s, room + 1.5 * s) {
                dc.FillGeometry(&body, &b, None);
            }
            // A crisp, bright crest along the top, and a faint cool line just under it that
            // gives the drift some roundness.
            if let Some(crest) = outline(false) {
                if let Ok(b) = dc.CreateSolidColorBrush(&col(1.0, 1.0, 1.0, 0.95), None) {
                    dc.DrawGeometry(&crest, &b, (1.1 * s).max(1.0), None);
                }
                let mut before = windows::Foundation::Numerics::Matrix3x2::default();
                dc.GetTransform(&mut before);
                dc.SetTransform(&(windows::Foundation::Numerics::Matrix3x2::translation(0.0, 1.6 * s) * before));
                if let Ok(b) = dc.CreateSolidColorBrush(&col(0.70, 0.80, 0.95, 0.30), None) {
                    dc.DrawGeometry(&crest, &b, (0.9 * s).max(1.0), None);
                }
                dc.SetTransform(&before);
            }
        });
    }
}
