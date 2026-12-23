//! The speed graph in a copy's details: how much of the copy is done to the
//! right, the speed up.
//!
//! [`SpeedGraph`] gathers the points from the agent's statuses, [`GraphView`]
//! draws them. Statuses come in steps; the view follows them a moment later
//! and glides from one to the next. It asks for a new frame only once the
//! line would have moved by a pixel, so a copy of hours costs next to nothing
//! to draw, and nothing is drawn while the graph can't be seen.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use gannet_api::v1::JobStatus;
use gpui_kit::component::ActiveTheme as _;
use gpui_kit::{
    Bounds, Context, Hsla, IntoElement, ParentElement as _, PathBuilder, Pixels, Point, Render,
    Styled as _, Task, Window, canvas, div, fill, point, px, size,
};

use crate::model::thousands;
use crate::prefs::Prefs;

/// The height of the graph.
const HEIGHT: f32 = 56.;

/// The least time between two points.
const STEP_MS: u64 = 500;
/// A point for every this part of the copy at most: about two pixels.
const STEPS: u64 = 500;
/// Speeds are measured over this long at least: bytes come in blocks of many
/// megabytes, which makes shorter ones jump.
const RECENT_MS: u64 = 2_000;
/// No new bytes for this long is drawn as a drop to nothing. Less may only
/// be the wait for a slow copy's next block.
const STILL_MS: u64 = 2_000;

/// Speeds this many times those of most of the copy may be cut off at the
/// top, so that the rest can be told apart.
const CUT: f64 = 1.5;
/// Speeds that were in the graph stay in it up to this many times, so that
/// its scale does not go back and forth.
const KEEP: f64 = 1.8;
/// What is cut off is at most this share of the time...
const CUT_TIME: f64 = 0.2;
/// ...and of what is drawn.
const CUT_WIDTH: f64 = 0.5;

/// A copy's speed against how much of it is done: the whole copy, as far as
/// the window saw it run.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SpeedGraph {
    points: Vec<At>,
    /// The end of the line, between the last point and the next one.
    head: Option<At>,
    /// The last statuses, back to [`RECENT_MS`] ago.
    recent: VecDeque<Status>,
    /// The status the next point counts from.
    from: Option<Status>,
    /// The copy's running time at the last status.
    now_ms: u64,
    /// When bytes last came.
    moved_ms: u64,
    /// All of the copy.
    total: u64,
    /// The speed at the top of the graph.
    top: u64,
    /// The copy has ended.
    ended: bool,
}

/// A place on the line.
#[derive(Debug, Clone, Copy, PartialEq)]
struct At {
    /// The copy's running time.
    ms: u64,
    /// Bytes at the target.
    done: u64,
    /// Bytes per second.
    speed: u64,
}

/// What a status said.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Status {
    ms: u64,
    /// Bytes at the target, with those that were there before.
    done: u64,
    /// Bytes copied.
    copied: u64,
}

impl Status {
    fn speed_since(self, before: Self) -> u64 {
        self.copied.saturating_sub(before.copied) * 1000 / (self.ms - before.ms).max(1)
    }
}

impl SpeedGraph {
    /// Take a status of the running job.
    pub fn sample(&mut self, job: &JobStatus) {
        let now = Status {
            ms: job.elapsed_ms,
            done: job.bytes_done.min(job.bytes_total),
            copied: job.bytes_done.saturating_sub(job.bytes_skipped),
        };
        let (Some(from), Some(&last)) = (self.from, self.recent.back()) else {
            self.from = Some(now);
            self.recent.push_back(now);
            self.moved_ms = now.ms;
            return;
        };
        if job.bytes_total == 0 || now.ms <= last.ms {
            return;
        }
        self.total = job.bytes_total;
        self.now_ms = now.ms;
        if now.done > last.done {
            self.moved_ms = now.ms;
        }
        self.recent.push_back(now);
        while self.recent.len() > 2 && self.recent[1].ms + RECENT_MS <= now.ms {
            self.recent.pop_front();
        }
        if now.ms - self.moved_ms >= STILL_MS {
            self.stand_still(from, now);
        } else if now.ms - from.ms >= STEP_MS {
            if now.done - from.done.min(now.done) >= self.step() {
                let since = [from, self.recent[0]].into_iter().min_by_key(|s| s.ms);
                self.push(from, now, now.speed_since(since.unwrap_or(from)));
                self.from = Some(now);
                self.head = None;
            } else if !self.points.is_empty() {
                self.head = Some(At {
                    ms: now.ms,
                    done: now.done,
                    speed: now.speed_since(self.recent[0]),
                });
            }
        }
        self.top = self.fitting_top();
    }

    /// The job has ended: the graph reaches as far as it got.
    pub fn finish(&mut self, job: &JobStatus) {
        if self.ended {
            return;
        }
        self.ended = true;
        self.from = None;
        self.recent.clear();
        let done = job.bytes_done.min(self.total);
        if let Some(last) = self.last().filter(|last| done > last.done) {
            self.points.extend(self.head.take());
            self.head = Some(At {
                ms: job.elapsed_ms.max(last.ms + 1),
                done,
                speed: last.speed,
            });
        }
    }

    /// Bytes between two points.
    fn step(&self) -> u64 {
        (self.total / STEPS).max(1)
    }

    fn push(&mut self, from: Status, now: Status, speed: u64) {
        if self.points.is_empty() {
            self.points.push(At {
                ms: from.ms,
                done: from.done,
                speed,
            });
        }
        self.points.push(At {
            ms: now.ms,
            done: now.done,
            speed,
        });
    }

    /// Nothing comes: one drop, however long it takes, and one for all that
    /// are too close to tell apart.
    fn stand_still(&mut self, from: Status, now: Status) {
        let nothing = At {
            ms: now.ms,
            done: now.done,
            speed: 0,
        };
        let step = self.step();
        self.head = None;
        match self.points.last_mut() {
            Some(last) if last.speed == 0 && now.done - last.done.min(now.done) < step => {
                *last = nothing;
            }
            _ => {
                if now.done > from.done {
                    let until = Status {
                        ms: self.moved_ms.max(from.ms + 1),
                        ..now
                    };
                    self.push(from, until, until.speed_since(from));
                } else if self.points.is_empty() {
                    self.points.push(nothing);
                }
                self.points.push(nothing);
            }
        }
        self.from = Some(now);
        self.recent.clear();
        self.recent.push_back(now);
    }

    fn last(&self) -> Option<At> {
        self.head.or_else(|| self.points.last().copied())
    }

    /// Whether there is a line to draw.
    pub fn has_line(&self) -> bool {
        self.points.len() + usize::from(self.head.is_some()) > 1
    }

    fn line(&self) -> impl Iterator<Item = At> + '_ {
        self.points.iter().copied().chain(self.head)
    }

    /// The highest speed so far.
    fn peak(&self) -> u64 {
        self.line().map(|p| p.speed).max().unwrap_or(0)
    }

    /// The speed at the top of the graph, a round number. It is above the
    /// speeds of the copy but for a burst: a short time much faster than the
    /// rest, which would press all the rest flat.
    pub fn top(&self) -> u64 {
        self.top.max(round_up(0))
    }

    fn fitting_top(&self) -> u64 {
        let mut stretches: Vec<(u64, u64, u64)> = self
            .points
            .windows(2)
            .map(|p| {
                (
                    p[1].speed,
                    p[1].ms.saturating_sub(p[0].ms),
                    p[1].done.saturating_sub(p[0].done),
                )
            })
            .collect();
        stretches.sort_unstable_by(|a, b| b.cmp(a));
        let time: u64 = stretches.iter().map(|s| s.1).sum();
        let width: u64 = stretches.iter().map(|s| s.2).sum();
        // The highest speed that may not be cut off.
        let (mut t, mut w) = (0, 0);
        let most = stretches
            .iter()
            .find(|s| {
                t += s.1;
                w += s.2;
                t as f64 > time as f64 * CUT_TIME || w as f64 > width as f64 * CUT_WIDTH
            })
            .map_or(0, |s| s.0);
        let top_with = |times: f64| {
            let limit = (most as f64 * times) as u64;
            let highest = self.line().map(|p| p.speed).filter(|s| *s <= limit).max();
            let highest = highest.unwrap_or(most);
            // Room for the line itself.
            round_up(highest.saturating_add(highest / 30))
        };
        let (wanted, kept) = (top_with(CUT), top_with(KEEP));
        if wanted > self.top || kept < self.top {
            wanted
        } else {
            self.top
        }
    }
}

/// The next round number, at least 1 MB/s.
fn round_up(speed: u64) -> u64 {
    let mut unit = 1_000_000_u64;
    loop {
        for tenths in [10, 15, 20, 30, 40, 50, 60, 80] {
            let round = unit / 10 * tenths;
            if speed <= round {
                return round;
            }
        }
        let Some(next) = unit.checked_mul(10).filter(|n| n.checked_mul(8).is_some()) else {
            return speed;
        };
        unit = next;
    }
}

/// "500 MB/s", "1.5 GB/s".
fn speed_label(speed: u64) -> String {
    let (unit, name) = if speed >= 1_000_000_000 {
        (1_000_000_000, "GB/s")
    } else {
        (1_000_000, "MB/s")
    };
    let tenths = (speed + unit / 20) / (unit / 10);
    match (tenths / 10, tenths % 10) {
        (whole, 0) => format!("{} {name}", thousands(whole)),
        (whole, part) => format!("{}.{part} {name}", thousands(whole)),
    }
}

/// How long the line stays behind the last status: it is drawn where the
/// copy was then, so the next point is known before the line gets there.
const BEHIND_MS: f64 = 600.;
/// The same once the copy has ended.
const BEHIND_ENDED_MS: f64 = 250.;
/// How long the scale takes to change, about.
const SCALE_MS: f64 = 300.;
/// The least time between two frames.
const FRAME: Duration = Duration::from_micros(16_600);
/// Waits up to this long count the display's frames: timers are too coarse.
const BY_FRAMES: Duration = Duration::from_millis(40);

/// The part of the graph that moves.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Shown {
    /// The line is drawn up to this running time of the copy.
    ms: f64,
    /// The speed at the top.
    top: f64,
}

impl Shown {
    /// As a graph is first shown: all of it, or gliding from its start.
    fn first(graph: &SpeedGraph) -> Self {
        let from = match graph.points.first() {
            Some(first) if graph.points.len() < 4 && !graph.ended => Some(*first),
            _ => graph.last(),
        };
        Self {
            ms: from.map_or(0., |p| p.ms as f64),
            top: graph.top() as f64,
        }
    }

    /// Move on by `passed`, in a graph as wide and high in the display's
    /// pixels as `size`. Returns the wait until something has moved by a
    /// pixel, `None` once all of it is shown.
    fn step(
        &mut self,
        graph: &SpeedGraph,
        passed: Duration,
        (width, height): (f64, f64),
    ) -> Option<Duration> {
        let passed = passed.as_secs_f64() * 1000.;
        let behind = if graph.ended {
            BEHIND_ENDED_MS
        } else {
            BEHIND_MS
        };
        let (last, top) = (graph.last()?, graph.top() as f64);
        let end = last.ms as f64;
        let to = if graph.ended {
            end
        } else {
            graph.now_ms as f64
        };
        self.ms = (to - (to - self.ms).max(0.) * (-passed / behind).exp()).min(end);
        self.top = top * (self.top / top).powf((-passed / SCALE_MS).exp());

        // How far there is to go, in pixels, and how fast.
        let x = |done: u64| done as f64 / graph.total.max(1) as f64 * width;
        let y = |speed: f64| (speed / top).min(1.) * height;
        let mut at = curve_at(graph, self.ms);
        let mut line = 0.;
        for p in graph.line().filter(|p| p.ms as f64 > self.ms) {
            line += (x(p.done) - at.0 * width).abs() + (y(p.speed as f64) - y(at.1)).abs();
            at = (x(p.done) / width, p.speed as f64);
        }
        let scale = (self.top / top).ln().abs() * height;
        if line < 1. && scale < 1. {
            *self = Self { ms: end, top };
            return None;
        }
        let speed = (to - self.ms) / behind;
        let per_ms = line / (end - self.ms).max(1.) * speed + scale / SCALE_MS;
        Some(Duration::from_secs_f64((1. / per_ms / 1000.).min(1.)).max(FRAME))
    }
}

/// The part done and the speed at a running time, on the line between the
/// points.
fn curve_at(graph: &SpeedGraph, ms: f64) -> (f64, f64) {
    let total = graph.total.max(1) as f64;
    let points: Vec<At> = graph.line().collect();
    let next = points.partition_point(|p| p.ms as f64 <= ms);
    let place = |p: At| (p.done as f64 / total, p.speed as f64);
    match (next.checked_sub(1).map(|i| points[i]), points.get(next)) {
        (Some(a), Some(b)) => {
            let t = (ms - a.ms as f64) / (b.ms - a.ms).max(1) as f64;
            let i = next - 1;
            let ((x0, _), (x1, _)) = (place(a), place(*b));
            (x0 + (x1 - x0) * t, between(&points, i, t))
        }
        (Some(p), None) => place(p),
        (None, Some(p)) => place(*p),
        (None, None) => (0., 0.),
    }
}

/// The speed at `t`, 0 to 1, of the way from point `i` to the next: a smooth
/// line through the points that never goes above or below two neighbors.
fn between(points: &[At], i: usize, t: f64) -> f64 {
    let (a, b) = (points[i], points[i + 1]);
    let (y0, y1) = (a.speed as f64, b.speed as f64);
    let width = b.done.saturating_sub(a.done) as f64;
    if width == 0. {
        return y0 + (y1 - y0) * t;
    }
    let (m0, m1) = (slope(points, i) * width, slope(points, i + 1) * width);
    let (t2, t3) = (t * t, t * t * t);
    y0 * (2. * t3 - 3. * t2 + 1.)
        + m0 * (t3 - 2. * t2 + t)
        + y1 * (3. * t2 - 2. * t3)
        + m1 * (t3 - t2)
}

/// The slope of the line at point `i` (Fritsch and Butland).
fn slope(points: &[At], i: usize) -> f64 {
    let rise = |a: At, b: At| {
        let width = b.done.saturating_sub(a.done) as f64;
        (width > 0.).then(|| ((b.speed as f64 - a.speed as f64) / width, width))
    };
    let before = i.checked_sub(1).and_then(|h| rise(points[h], points[i]));
    let after = points.get(i + 1).and_then(|next| rise(points[i], *next));
    match (before, after) {
        (Some((s0, w0)), Some((s1, w1))) if s0 * s1 > 0. => {
            let (a, b) = (w0 + 2. * w1, 2. * w0 + w1);
            (a + b) / (a / s0 + b / s1)
        }
        _ => 0.,
    }
}

/// The line up to a running time, as parts of the graph's width and height
/// from its lower left corner; `step` is the finest part of the width.
fn outline(graph: &SpeedGraph, shown: Shown, step: f64) -> Vec<(f32, f32)> {
    let total = graph.total.max(1) as f64;
    let points: Vec<At> = graph.line().collect();
    let height = |speed: f64| (speed / shown.top).clamp(0., 1.) as f32;
    let mut line = Vec::with_capacity(points.len() * 2);
    let Some(first) = points.first() else {
        return line;
    };
    line.push((
        (first.done as f64 / total) as f32,
        height(first.speed as f64),
    ));
    for (i, p) in points.windows(2).enumerate() {
        let (a, b) = (p[0], p[1]);
        if a.ms as f64 >= shown.ms {
            break;
        }
        let until = ((shown.ms - a.ms as f64) / (b.ms - a.ms).max(1) as f64).min(1.);
        let (x0, x1) = (a.done as f64 / total, b.done as f64 / total);
        let parts = ((x1 - x0) * until / step).ceil().clamp(1., 400.) as u32;
        for part in 1..=parts {
            let t = until * f64::from(part) / f64::from(parts);
            line.push(((x0 + (x1 - x0) * t) as f32, height(between(&points, i, t))));
        }
    }
    line
}

/// Draws the graph of one job.
#[derive(Debug, Default)]
pub struct GraphView {
    job: Option<u64>,
    graph: SpeedGraph,
    shown: Option<Shown>,
    /// When `shown` was last moved on.
    moved: Option<Instant>,
    /// The width it was last drawn in.
    width: std::rc::Rc<std::cell::Cell<Option<Pixels>>>,
    /// Waits to draw again.
    wake: Option<Task<()>>,
    /// Asked for the display's next frame.
    frame_asked: bool,
}

impl GraphView {
    /// Show `graph`, of `job`.
    pub fn show(&mut self, job: u64, graph: &SpeedGraph, cx: &mut Context<'_, Self>) {
        if self.job != Some(job) {
            (self.job, self.shown, self.moved) = (Some(job), None, None);
        } else if self.graph == *graph {
            return;
        }
        self.graph.clone_from(graph);
        cx.notify();
    }

    /// Move the line on, and draw again when that is worth it.
    fn step(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) -> Shown {
        let now = Instant::now();
        let passed = self.moved.replace(now).map_or(Duration::ZERO, |m| now - m);
        let mut shown = self.shown.unwrap_or_else(|| Shown::first(&self.graph));
        let scale = f64::from(window.scale_factor());
        let width = self.width.get().map_or(1_000., |w| f64::from(f32::from(w)));
        let size = (width * scale, f64::from(HEIGHT) * scale);
        // Turned off in Settings: at once where the last status is.
        let steps = cx.try_global::<Prefs>().is_some_and(|p| p.no_smooth_graph);
        let passed = if steps || cx.reduce_motion() {
            Duration::MAX
        } else {
            passed
        };
        let wait = shown.step(&self.graph, passed, size);
        self.shown = Some(shown);
        self.wake = None;
        if let Some(wait) = wait.filter(|_| window.is_visible()) {
            if wait <= BY_FRAMES {
                self.ask_frame(now + wait, window, cx);
            } else {
                self.wake = Some(cx.spawn(async move |this, cx| {
                    cx.background_executor().timer(wait).await;
                    let _ = this.update(cx, |_, cx| cx.notify());
                }));
            }
        }
        shown
    }

    /// Draw at the display's frame nearest to `due`.
    fn ask_frame(&mut self, due: Instant, window: &mut Window, cx: &mut Context<'_, Self>) {
        if std::mem::replace(&mut self.frame_asked, true) {
            return;
        }
        cx.on_next_frame(window, move |this, window, cx| {
            this.frame_asked = false;
            if Instant::now() + FRAME / 4 >= due {
                cx.notify();
            } else {
                this.ask_frame(due, window, cx);
            }
        });
    }
}

impl Render for GraphView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) -> impl IntoElement {
        let shown = self.step(window, cx);
        let top = self.graph.top();
        let peak = self.graph.peak();
        let step = 2. / self.width.get().map_or(1_000., |w| f64::from(f32::from(w)));
        let line = outline(&self.graph, shown, step);
        let width = self.width.clone();
        let theme = cx.theme();
        let track = crate::palette::semantic(cx).track;
        let (edge, area, rule): (Hsla, Hsla, Hsla) = (
            theme.link,
            theme.progress_bar.opacity(0.75),
            theme.chart_grid,
        );
        // The label stays at its speed while the scale changes.
        let label_at = HEIGHT * (1. - (top as f64 / shown.top) as f32);
        div()
            .relative()
            .w_full()
            .h(px(HEIGHT))
            .overflow_hidden()
            .child(
                canvas(
                    |_, _, _| (),
                    move |bounds, (), window, _| {
                        width.set(Some(bounds.size.width));
                        paint(bounds, &line, [track, rule, area, edge], window);
                    },
                )
                .size_full(),
            )
            .child(
                div()
                    .absolute()
                    .inset_0()
                    .border_1()
                    .border_color(theme.border),
            )
            .child(
                div()
                    .absolute()
                    .right(px(3.))
                    .top(px(3. + label_at))
                    .px(px(3.))
                    .bg(track.opacity(0.8))
                    .text_size(px(10.5))
                    .text_color(theme.muted_foreground)
                    .child(if peak > top {
                        format!("peak {} · {}", speed_label(peak), speed_label(top))
                    } else {
                        speed_label(top)
                    }),
            )
    }
}

fn paint(
    bounds: Bounds<Pixels>,
    line: &[(f32, f32)],
    [track, rule, area, edge]: [Hsla; 4],
    window: &mut Window,
) {
    let (left, bottom) = (bounds.left(), bounds.bottom());
    window.paint_quad(fill(bounds, track));
    for i in 1..4 {
        let y = bounds.top() + bounds.size.height * (i as f32 / 4.);
        window.paint_quad(fill(
            Bounds::new(point(left, y), size(bounds.size.width, px(1.))),
            rule,
        ));
    }
    let at = |&(x, y): &(f32, f32)| -> Point<Pixels> {
        point(
            left + bounds.size.width * x,
            bottom - bounds.size.height * y,
        )
    };
    let (Some(first), Some(last)) = (line.first().map(at), line.last().map(at)) else {
        return;
    };
    let mut below = PathBuilder::fill();
    let mut above = PathBuilder::stroke(px(1.5));
    below.move_to(point(first.x, bottom));
    below.line_to(first);
    above.move_to(first);
    for p in &line[1..] {
        below.line_to(at(p));
        above.line_to(at(p));
    }
    below.line_to(point(last.x, bottom));
    below.close();
    if let (Ok(below), Ok(above)) = (below.build(), above.build()) {
        window.paint_path(below, area);
        window.paint_path(above, edge);
    }
    window.paint_quad(fill(
        Bounds::new(
            point(last.x, bounds.top()),
            size(px(1.), bounds.size.height),
        ),
        edge,
    ));
}

#[cfg(test)]
mod tests {
    use super::*;

    const MB: u64 = 1_000_000;

    /// A copy of `total` whose speed at each 100 ms `speed` tells.
    fn copy(total: u64, speed: impl Fn(u64) -> u64) -> (SpeedGraph, JobStatus) {
        let mut graph = SpeedGraph::default();
        let mut job = JobStatus {
            bytes_total: total,
            ..Default::default()
        };
        while job.bytes_done < total && job.elapsed_ms < 100_000_000 {
            graph.sample(&job);
            job.elapsed_ms += 100;
            job.bytes_done += speed(job.elapsed_ms) / 10;
        }
        (graph, job)
    }

    #[test]
    fn it_covers_the_whole_copy() {
        for hours in [1, 10] {
            let (mut graph, job) = copy(hours * 360_000 * MB, |_| 100 * MB);
            assert!(graph.points.len() <= STEPS as usize + 1);
            assert!(graph.line().all(|p| p.speed == 100 * MB));
            assert!(graph.points.is_sorted_by(|a, b| a.done < b.done));
            assert_eq!(graph.top(), 150 * MB);
            graph.finish(&job);
            assert_eq!(graph.last().unwrap().done, job.bytes_total);
        }
    }

    #[test]
    fn standing_still_is_one_drop() {
        let still = |ms| {
            if (10_000..60_000).contains(&ms) {
                0
            } else {
                100 * MB
            }
        };
        let (graph, _) = copy(10_000 * MB, still);
        assert_eq!(graph.points.iter().filter(|p| p.speed == 0).count(), 1);
        // A copy that stops all the time does not pile up points.
        let (graph, _) = copy(1_000_000 * MB, |ms| {
            if ms % 6_000 < 3_000 { 0 } else { 100 * MB }
        });
        assert!(graph.points.len() <= 3 * STEPS as usize);
    }

    #[test]
    fn a_burst_is_cut_off_once_it_is_a_small_part() {
        let burst = |ms| {
            let hills = 100 + 20 * (ms / 5_000 % 2);
            if ms <= 5_000 { 1_200 * MB } else { hills * MB }
        };
        // Most of what is drawn: all of it fits.
        assert_eq!(copy(7_000 * MB, burst).0.top(), 1_500 * MB);
        let (graph, _) = copy(50_000 * MB, burst);
        assert_eq!(graph.top(), 150 * MB);
        assert!(graph.peak() >= 1_190 * MB);
        // Higher, but not by much: nothing is cut off.
        let (graph, _) = copy(50_000 * MB, |ms| if ms <= 5_000 { 140 } else { 100 } * MB);
        assert_eq!(graph.top(), 150 * MB);
        // A copy that turns slow near its end keeps its scale.
        let (graph, _) = copy(50_000 * MB, |ms| if ms <= 80_000 { 500 } else { 20 } * MB);
        assert_eq!(graph.top(), 600 * MB);
    }

    #[test]
    fn the_line_goes_through_the_points_and_not_beyond_them() {
        let (graph, _) = copy(10_000 * MB, |ms| (100 + ms / 500 * 37 % 90) * MB);
        let points: Vec<At> = graph.line().collect();
        for i in 0..points.len() - 1 {
            let (a, b) = (points[i].speed as f64, points[i + 1].speed as f64);
            assert_eq!((between(&points, i, 0.), between(&points, i, 1.)), (a, b));
            for t in 1..20 {
                let y = between(&points, i, f64::from(t) / 20.);
                assert!(y >= a.min(b) - 1. && y <= a.max(b) + 1.);
            }
        }
    }

    /// Frames in ten seconds of a running copy that takes `secs`.
    fn frames(secs: u64) -> usize {
        let mut graph = SpeedGraph::default();
        let mut shown = None;
        let (mut frames, mut next, mut drawn) = (0, 0., 0);
        for ms in 0..20_000_u64 {
            if ms % 100 == 0 {
                graph.sample(&JobStatus {
                    bytes_total: secs * 100 * MB,
                    bytes_done: ms * MB / 10,
                    elapsed_ms: ms,
                    ..Default::default()
                });
            }
            if !graph.has_line() || (ms as f64) < next {
                continue;
            }
            let shown = shown.get_or_insert_with(|| Shown::first(&graph));
            let before = shown.ms;
            let wait = shown.step(&graph, Duration::from_millis(ms - drawn), (1_300., 56.));
            drawn = ms;
            assert!(shown.ms >= before, "never back");
            next = ms as f64 + wait.map_or(100., |w| w.as_secs_f64() * 1000.);
            frames += usize::from(ms >= 10_000 && wait.is_some());
        }
        frames
    }

    #[test]
    fn a_long_copy_needs_few_frames() {
        let (short, long) = (frames(20), frames(3_600));
        assert!((500..=610).contains(&short), "{short}");
        assert!(long <= 20, "{long}");
    }

    #[test]
    fn it_comes_to_rest_where_the_copy_ended() {
        let (mut graph, job) = copy(3_000 * MB, |_| 100 * MB);
        let mut shown = Shown::first(&graph);
        graph.finish(&job);
        let mut steps = 0;
        while shown.step(&graph, FRAME, (1_300., 56.)).is_some() {
            steps += 1;
            assert!(steps < 120, "about two seconds at most");
        }
        assert_eq!(shown.ms, graph.last().unwrap().ms as f64);
        let line = outline(&graph, shown, 0.002);
        assert_eq!(line.last().unwrap().0, 1.);
    }

    #[test]
    fn without_gliding_it_is_at_the_last_point_at_once() {
        let (graph, _) = copy(3_000 * MB, |ms| (100 + ms / 1_000 % 5) * MB);
        let mut shown = Shown { ms: 0., top: 1e9 };
        assert_eq!(shown.step(&graph, Duration::MAX, (1_300., 56.)), None);
        assert_eq!(shown.ms, graph.last().unwrap().ms as f64);
        assert_eq!(shown.top, graph.top() as f64);
    }

    #[test]
    fn labels_are_round_numbers() {
        let label = |mb: u64| speed_label(round_up(mb * MB));
        assert_eq!(label(0), "1 MB/s");
        assert_eq!(label(110), "150 MB/s");
        assert_eq!(label(150), "150 MB/s");
        assert_eq!(label(151), "200 MB/s");
        assert_eq!(label(1_100), "1.5 GB/s");
        assert_eq!(label(2_800), "3 GB/s");
        assert_eq!(speed_label(1_234 * MB), "1.2 GB/s");
        assert_eq!(speed_label(999_990_000), "1,000 MB/s");
        round_up(u64::MAX);
    }
}
