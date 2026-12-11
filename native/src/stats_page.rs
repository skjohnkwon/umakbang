//! The Stats page (`StatsPage.tsx`, `Charts.tsx`): tiles, bar charts, lists and heatmaps, every
//! one coloured by the visualizer ramp - a bar ends as far up the ramp as its value reaches up
//! the axis, since one gradient spans the whole plot rather than each bar.
//!
//! The page changes shape with the size of what it is showing. A week holds a handful of
//! projects, and charts built for hundreds of them drew one fat bar or a heatmap with three
//! dots in it; so a short range is read project by project, a few months as patterns (weeks,
//! a calendar, the weekday-by-hour grid), and a year or more as trends (months, years, the
//! distributions). Any stretch can be sliced out of "Over time" by dragging across it, any bar
//! clicked into, and any year picked.
//!
//! "Over time" is also a scrubber. It always shows the whole range the buttons picked; pressing
//! on it marks a window, dragging marks a wider one, and pressing inside the window carries it
//! along the timeline - and the rest of the page is that window, recomputed as it moves. That
//! is only possible because the slow part is done once: `stats::bake` picks the projects out
//! of the library and folds renders into works up front, so each move is a pass over a few
//! thousand numbers. Bars, cells and meters glide to their new values rather than jumping, so
//! a habit changing across months reads as movement rather than as a flicker.
//!
//! Charts are painted; their labels are text elements laid over them, because only the tree
//! can draw text. Each chart registers its geometry so the app can turn a pointer position
//! into the bar or cell under it for the tooltip, the click and the drag.

use crate::localtime::{format_day, WEEKDAY_NAMES};
use crate::screen::{style, tnum, Action, State};
use crate::stats::{self, format_hours, format_minutes, thousands, Grain, Music, Project, Stats, RANGES};
use crate::theme::Theme;
use crate::ui::color::Rgba;
use crate::ui::text::TextStyle;
use crate::ui::tree::{col, div, icon, paint, text, El};
use resvg::tiny_skia::{FillRule, GradientStop, LinearGradient, Paint, PathBuilder, PixmapMut, Point, SpreadMode, Stroke, Transform};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::time::Instant;

pub struct Figures {
    pub stats: Stats,
    pub music: Music,
    /// The same figures for the stretch before, for the tiles' comparisons; none for all time.
    pub previous: Option<Stats>,
    /// Every year with a dated project, oldest first: the year picker.
    pub years: Vec<i64>,
    /// How a sentence names what is shown ("the last 7 days", "2024", "Mar 3 – Apr 12, 2025"),
    /// and the stretch it is compared with.
    pub label: String,
    pub previous_label: String,
    /// All time, with no slice: the one view that counts undated projects.
    pub all: bool,
    /// The whole range the buttons picked, bucketed for "Over time" - which stays put while a
    /// window moves across it - and how a sentence names it.
    pub timeline: Rc<Vec<stats::Bucket>>,
    pub grain: Grain,
    pub base_label: String,
}

/// Where a chart's items sit, in logical pixels from its own top-left: what the app maps a
/// pointer through.
#[derive(Clone, Copy, Debug)]
pub enum Geom {
    /// `n` equal slots across `width`.
    Bars { n: usize, width: f32 },
    /// A grid of `rows` x `cols` cells starting at `left`, `pitch_x` and `pitch_y` apart.
    Grid { rows: usize, cols: usize, left: f32, pitch_x: f32, pitch_y: f32 },
}

impl Geom {
    pub fn index_at(&self, x: f32, y: f32) -> Option<usize> {
        match *self {
            Geom::Bars { n, width } if n > 0 && x >= 0.0 && x < width => Some(((x / (width / n as f32)) as usize).min(n - 1)),
            Geom::Grid { rows, cols, left, pitch_x, pitch_y } if x >= left && y >= 0.0 => {
                let (c, r) = (((x - left) / pitch_x) as usize, (y / pitch_y) as usize);
                (c < cols && r < rows).then_some(r * cols + c)
            }
            _ => None,
        }
    }
}

#[derive(Default)]
pub struct StatsState {
    pub figures: Option<Rc<Figures>>,
    pub range: usize,
    /// "Over time" plots project counts instead of hours.
    pub timeline_projects: bool,
    /// "Day by day" plots hours instead of project counts.
    pub activity_hours: bool,
    pub scroll: f32,
    pub hover: Option<(u8, usize)>,
    pub geoms: RefCell<HashMap<u8, Geom>>,
    /// The footnotes, wrapped to the page's width by the app (only it can measure text).
    pub notes: Vec<Vec<String>>,
    /// A range picked in place of the buttons' - a year, or a window zoomed into - which the
    /// timeline then spans.
    pub slice: Option<(f64, f64)>,
    /// The window on the timeline, first and last bar: what the rest of the page shows.
    pub window: Option<(usize, usize)>,
    /// A press on the timeline still held.
    pub scrub: Option<Scrub>,
    /// Whether values glide (false for a shot, which has no frames to glide over).
    pub animate: bool,
    /// Every animated value as last drawn, by chart and item.
    anim: RefCell<HashMap<u64, f32>>,
    /// How far this frame closes the gap to a target, from the time since the last.
    ease_k: Cell<f32>,
    last_frame: Cell<Option<Instant>>,
    /// Something is still on its way: the app draws another frame.
    pub animating: Cell<bool>,
}

/// What a held press on the timeline is doing.
#[derive(Clone, Copy, Debug)]
pub enum Scrub {
    /// Marking a window out from the bar pressed.
    Mark { anchor: usize },
    /// Carrying the window: the bar it was picked up by, and where it was.
    Carry { grab: usize, from: (usize, usize) },
}

impl StatsState {
    /// Moves an animated value toward `target` and returns where it is now. Items appear from
    /// zero, so a chart drawn for the first time grows into place.
    fn ease(&self, key: u64, target: f32) -> f32 {
        if !self.animate {
            return target;
        }
        let mut map = self.anim.borrow_mut();
        let current = map.entry(key).or_insert(0.0);
        let next = *current + (target - *current) * self.ease_k.get();
        let next = if (target - next).abs() < 0.002 {
            target
        } else {
            self.animating.set(true);
            next
        };
        *current = next;
        next
    }

    /// The window `scrub` makes with the pointer over bar `at`, out of `n`.
    pub fn scrubbed(scrub: Scrub, at: usize, n: usize) -> (usize, usize) {
        match scrub {
            Scrub::Mark { anchor } => (anchor.min(at), anchor.max(at)),
            Scrub::Carry { grab, from } => {
                let len = from.1 - from.0;
                let start = (from.0 as i64 + at as i64 - grab as i64).clamp(0, (n.saturating_sub(1) - len.min(n.saturating_sub(1))) as i64) as usize;
                (start, start + len)
            }
        }
    }
}

fn key(chart: u8, item: usize) -> u64 {
    ((chart as u64) << 32) | item as u64
}

/* ------------------------------------------------------------------ chart ids */

pub const TIMELINE: u8 = 0;
const HOUR_BARS: u8 = 1;
const START_HEAT: u8 = 4;
const HISTOGRAM: u8 = 5;
const TEMPOS: u8 = 6;
const KEYS: u8 = 7;
/// One calendar per year, newest first.
const CALENDAR: u8 = 20;
/// Meters, which have no geometry of their own: only their animation keys.
const LOG_METERS: u8 = 60;
const TOP_METERS: u8 = 61;
const YEAR_METERS: u8 = 62;
const RANKED_METERS: u8 = 63;
/// The window's edges on the timeline, which glide like the bars do.
const WINDOW_EDGES: u8 = 64;

/// How much a range holds, which decides what the page shows of it.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Scale {
    /// Up to about a month: the projects one by one.
    Short,
    /// Up to about half a year: weeks, the calendar, habits.
    Medium,
    /// A year and more: months, years, distributions.
    Long,
}

fn scale_of(span_days: usize) -> Scale {
    match stats::grain_for(span_days.max(1)) {
        Grain::Day => Scale::Short,
        Grain::Week => Scale::Medium,
        Grain::Month => Scale::Long,
    }
}

/// The width the page lays out at: the pane less the scrollbar gutter, capped at 1100.
pub fn content_width(middle: f32) -> f32 {
    (middle - 10.0).min(1100.0) - 32.0
}

pub const NOTE_STYLE_SIZE: f32 = 11.0;

/// The footnotes as paragraphs, for the app to wrap.
pub fn notes(f: &Figures) -> Vec<String> {
    let s = &f.stats;
    let mut out = Vec::new();
    out.push(
        "Tempo is read from the FL Studio projects themselves, one entry per project, where an .flp states the number exactly and a detector only estimates it. \
         Keys come from the audio, counted per track rather than per file, so a piece exported as a master and an MP3 votes once. \
         Both leave out the folders excluded from the random button (Settings → Not your own work), since a sample pack's file names would otherwise decide what you write."
            .to_string(),
    );
    let cap = s.cap_hours.map_or("the threshold".to_string(), format_hours);
    let tail = if f.all {
        format!("Those {} undated projects still count toward the totals here, but are left out of anything plotted against time.", thousands((s.counted - s.dated) as i64))
    } else {
        "A date range can only hold projects with a usable date, so undated ones are excluded from these figures entirely. Switch to All to count them.".to_string()
    };
    out.push(format!(
        "FL Studio counts a project as \"open\", not as \"actively worked on\", so a session left running overnight inflates its total. \
         Outliers are normalised the way the original script did it - an IQR fence - capping anything over {cap} ({} of {} projects); the uncapped figure sits under the headline. \
         Every per-project figure here is the capped one, so a window left open for days lands in the same bucket as a long session rather than setting a record. \
         Backups are excluded so nothing is counted twice, and creation dates before {} are treated as unreliable. {tail}",
        s.capped_count,
        s.counted,
        stats::ANALYSIS_START_YEAR
    ));
    out.push("These stats come from the time-tracking record FL Studio writes into every .flp. Point umakbang at a folder containing your projects to see them.".to_string());
    out
}

fn plural(n: u32, noun: &str) -> String {
    format!("{} {noun}{}", thousands(n as i64), if n == 1 { "" } else { "s" })
}

/// Hours as a bar's own label, where "2h 10m" is too wide: "2.2h", "40m".
fn short_hours(v: f64) -> String {
    if v <= 0.0 {
        return String::new();
    }
    if v < 1.0 {
        return format!("{}m", (v * 60.0).round());
    }
    let s = format!("{v:.1}");
    format!("{}h", s.strip_suffix(".0").unwrap_or(&s))
}

/* ------------------------------------------------------------------ the page */

pub fn page(s: &State, t: &Theme, middle: f32) -> El<Action> {
    let st = &s.stats;
    st.geoms.borrow_mut().clear();
    // A spring-less ease: each frame closes a share of the gap set by the time since the last,
    // so it settles in the same time at 30 frames a second as at 144.
    let now = Instant::now();
    let dt = st.last_frame.replace(Some(now)).map_or(1.0, |at| now.duration_since(at).as_secs_f32()).min(0.1);
    st.ease_k.set(1.0 - (-dt / 0.075).exp());
    st.animating.set(false);
    let heat: Rc<Vec<[u8; 4]>> = Rc::new(s.visuals.borrow().palette.heat.clone());
    let width = content_width(middle);
    let scanning = s.scan_status.is_some();
    let Some(f) = st.figures.clone() else {
        return div().grow();
    };
    let (stats, music) = (&f.stats, &f.music);

    if stats.library_counted == 0 {
        let body = if scanning {
            col().items_center().gap(8.0).child(icon("loader2", 20.0, t.muted_foreground.alpha(0.6))).child(text("Reading project files - stats appear as they're parsed.", style(12.5, 400, t.muted_foreground)))
        } else {
            let mut c = col()
                .items_center()
                .gap(8.0)
                .child(icon("info", 20.0, t.muted_foreground.alpha(0.5)))
                .child(text("No FL Studio projects found.", style(12.5, 400, t.muted_foreground)));
            for line in st.notes.get(2).into_iter().flatten() {
                c = c.child(text(line.clone(), relaxed(11.5, t.muted_foreground.alpha(0.6))));
            }
            c
        };
        return div().grow().min_w(0.0).min_h0().items_center().justify_center().child(body);
    }

    let mut page = col().w(width + 32.0).p(16.0).gap(12.0);
    page = page.child(header(s, t, &f, scanning));

    if stats.counted == 0 {
        page = page.child(
            col()
                .items_center()
                .gap(6.0)
                .py(40.0)
                .px(16.0)
                .rounded(8.0)
                .border(t.border, 1.0)
                .bg(t.card.alpha(0.4))
                .child(icon("info", 16.0, t.muted_foreground.alpha(0.5)))
                .child(text(format!("No projects created in {}.", f.label), style(12.5, 400, t.muted_foreground)))
                .child(text("Pick a wider range - “All” covers everything umakbang has scanned.", style(11.5, 400, t.muted_foreground.alpha(0.6)))),
        );
    } else {
        page = projects(page, s, t, &f, &heat, width);
    }

    if music.library_with_key + music.library_with_tempo > 0 {
        page = music_panels(page, s, t, &f, &heat, width);
        if let Some(lines) = st.notes.first() {
            page = page.child(note(t, lines));
        }
    }
    if let Some(lines) = st.notes.get(1) {
        page = page.child(note(t, lines).pb(8.0));
    }

    div()
        .grow()
        .min_w(0.0)
        .min_h0()
        .scroll_named("stats", st.scroll)
        .scrollbar(t.border)
        // Not stretched to the viewport: the page's own height is what scrolls.
        .items_start()
        .child(div().grow().min_w(0.0).justify_center().pr(10.0).child(page))
}

fn segmented(t: &Theme) -> El<Action> {
    div().items_center().gap(2.0).p(2.0).rounded(6.0).border(t.border, 1.0).bg(t.card.alpha(0.4))
}

/// The title, what it counts, the slice being looked at, and the controls the whole page
/// answers to: the range buttons and, under them, the years.
fn header(s: &State, t: &Theme, f: &Figures, scanning: bool) -> El<Action> {
    let st = &s.stats;
    let muted = t.muted_foreground;
    let mut presets = segmented(t);
    for (i, (label, _)) in RANGES.iter().enumerate() {
        presets = presets.child(toggle(t, label, st.slice.is_none() && st.range == i, Action::StatsRange(i)));
    }
    // Ranges and years flow onto as many lines as the page needs: side by side when it is
    // wide, stacked when the visualizer panel has taken half of it.
    let mut controls = div().wrap().gap(8.0).child(presets);
    // One year is all of them: a picker with a single choice would only repeat "All".
    if f.years.len() > 1 {
        let mut years = segmented(t);
        for year in &f.years {
            let label = year.to_string();
            years = years.child(toggle(t, &label, st.slice.is_some() && f.base_label == label, Action::StatsYear(*year)));
        }
        controls = controls.child(years);
    }

    let backups = if f.stats.backups > 0 { format!(" ({} backups excluded)", thousands(f.stats.backups as i64)) } else { String::new() };
    let mut heading = col()
        .min_w(0.0)
        .grow()
        .child(div().items_center().gap(8.0).child(text("Production stats", style(15.0, 500, t.foreground))).maybe(scanning, |el| el.child(div().items_center().gap(6.0).child(icon("loader2", 12.0, muted)).child(text("still scanning", style(11.0, 400, muted))))))
        .child(text(format!("From FL Studio's per-project time tracking - {} across {}{backups}.", plural(f.stats.counted as u32, "project"), f.label), style(11.5, 400, muted.alpha(0.7))));
    // A zoomed-in range that is not a year has no button lit, so it carries its own way out.
    let zoomed = st.slice.is_some() && !f.years.iter().any(|y| y.to_string() == f.base_label);
    if zoomed || st.window.is_some() {
        let chip = |label: String, zoom: bool, clear: Action| {
            div()
                .h(22.0)
                .pl(8.0)
                .pr(4.0)
                .items_center()
                .gap(6.0)
                .rounded(6.0)
                .bg(t.secondary)
                .child(text(label, style(11.0, 500, t.primary)))
                .maybe(zoom, |el| el.child(div().h(16.0).px(5.0).items_center().rounded(4.0).hover_bg(t.accent).on(Action::StatsZoom).child(text("Zoom in", style(10.5, 500, muted)))))
                .child(div().size(16.0, 16.0).items_center().justify_center().rounded(4.0).hover_bg(t.accent).on(clear).child(icon("x", 11.0, muted)))
        };
        let mut chips = div().items_center().gap(6.0).mt(8.0);
        if zoomed {
            chips = chips.child(chip(f.base_label.clone(), false, Action::StatsClear(false)));
        }
        if st.window.is_some() {
            if zoomed {
                chips = chips.child(icon("chevron-right", 12.0, muted.alpha(0.6)));
            }
            chips = chips.child(chip(f.label.clone(), true, Action::StatsClear(true)));
        }
        heading = heading.child(chips);
    }
    col().gap(10.0).child(heading).child(controls)
}

/// The headline figures, each against the stretch before where there is one.
fn tiles(t: &Theme, f: &Figures, width: f32) -> El<Action> {
    let stats = &f.stats;
    let previous = f.previous.as_ref();
    // "the 6 months before" is too long for a tile; "prior 6 months" says the same.
    let short = match f.previous_label.strip_prefix("the ").and_then(|l| l.strip_suffix(" before")) {
        Some(middle) => format!("prior {middle}"),
        None => f.previous_label.clone(),
    };
    let versus = |delta: String| format!("{delta} vs {short}");
    let hours_delta = |now: f64, before: f64| {
        let d = now - before;
        // Whole hours past ten: "+23h 33m" is precision nobody reads in a comparison.
        let size = if d.abs() >= 10.0 { format!("{}h", thousands(d.abs().round() as i64)) } else { format_hours(d.abs()) };
        if d.abs() < 1.0 / 60.0 { format!("same as {short}") } else { versus(format!("{}{size}", if d > 0.0 { "+" } else { "−" })) }
    };
    let count_delta = |now: usize, before: usize| {
        let d = now as i64 - before as i64;
        if d == 0 { format!("same as {short}") } else { versus(format!("{}{}", if d > 0 { "+" } else { "−" }, thousands(d.abs()))) }
    };
    let streak_hint = if stats.current_streak > 0 && stats.current_streak == stats.longest_streak {
        "still going".to_string()
    } else if stats.current_streak > 0 {
        format!("{} running now", plural(stats.current_streak as u32, "day"))
    } else {
        stats.longest_streak_end.map_or(String::new(), |end| format!("ended {}", format_day(end, false, false)))
    };
    let share = if stats.span_days > 0 { (stats.active_days as f64 / stats.span_days as f64 * 100.0).round() } else { 0.0 };
    let tiles: Vec<(&str, String, String)> = vec![
        (
            "Time producing",
            format_hours(stats.normalized_hours),
            previous.map_or_else(|| format!("{} before capping", format_hours(stats.raw_hours)), |p| hours_delta(stats.normalized_hours, p.normalized_hours)),
        ),
        ("Projects", thousands(stats.counted as i64), previous.map_or_else(|| format!("{} with a date", thousands(stats.dated as i64)), |p| count_delta(stats.counted, p.counted))),
        ("Days in the studio", thousands(stats.active_days as i64), format!("of {} · {share}%", plural(stats.span_days as u32, "day"))),
        ("Longest streak", plural(stats.longest_streak as u32, "day"), streak_hint),
        ("Median project", format_minutes(stats.median_minutes), format!("mean {}", format_minutes(stats.mean_minutes))),
        (
            "Busiest day",
            stats.best_day.map_or("—".into(), |d| plural(d.count, "project")),
            stats.best_day.map_or(String::new(), |d| format!("{} · {}", format_day(d.ms, true, false), format_hours(d.hours))),
        ),
    ];
    let per_row = (((width + 8.0) / 150.0).floor() as usize).clamp(1, tiles.len());
    let per_row = if per_row >= 3 && per_row < tiles.len() { 3 } else { per_row };
    let tile_w = (width - (per_row - 1) as f32 * 8.0) / per_row as f32;
    let mut grid = col().gap(8.0);
    for chunk in tiles.chunks(per_row) {
        let mut row = div().gap(8.0);
        for (label, value, hint) in chunk {
            row = row.child(
                col()
                    .w(tile_w)
                    .rounded(8.0)
                    .border(t.border, 1.0)
                    .bg(t.card.alpha(0.4))
                    .px(12.0)
                    .py(10.0)
                    .child(text(label.to_string(), style(10.5, 500, t.muted_foreground)))
                    .child(text(value.clone(), TextStyle { line_height: 19.0 * 1.25, ..tnum(19.0, 600, t.foreground) }).mt(2.0))
                    .maybe(!hint.is_empty(), |el| el.child(text(hint.clone(), style(11.0, 400, t.muted_foreground.alpha(0.7))).mt(2.0))),
            );
        }
        grid = grid.child(row);
    }
    grid
}

fn projects(mut page: El<Action>, s: &State, t: &Theme, f: &Figures, heat: &Rc<Vec<[u8; 4]>>, width: f32) -> El<Action> {
    let st = &s.stats;
    let stats = &f.stats;
    let scale = scale_of(stats.span_days);
    let chart_w = width - 26.0;

    // Over time: the whole picked range at the grain it reads in, with the window marked.
    let (buckets, grain) = (&f.timeline, f.grain);
    let hours = !st.timeline_projects;
    let noun = match grain {
        Grain::Day => "day",
        Grain::Week => "week",
        Grain::Month => "month",
    };
    let busiest = buckets.iter().filter(|b| b.count > 0).max_by(|a, b| a.count.cmp(&b.count).then(a.hours.total_cmp(&b.hours)).then(b.start.total_cmp(&a.start)));
    let subtitle = match busiest {
        Some(b) if buckets.len() > 1 => format!("Busiest {noun} across {}: {}, {}", f.base_label, b.caption, plural(b.count, "project")),
        _ => String::new(),
    };
    let bars: Vec<Bar> = buckets.iter().map(|b| Bar { label: b.label.clone(), caption: b.caption.clone(), value: if hours { b.hours } else { b.count as f64 } }).collect();
    let format = move |v: f64| if hours { format_hours(v) } else { plural(v.round() as u32, "project") };
    let short = move |v: f64| if hours { short_hours(v) } else { format!("{}", v.round()) };
    let values: Option<&dyn Fn(f64) -> String> = if bars.len() <= 31 { Some(&short) } else { None };
    let hint = match st.window {
        Some(_) => "Drag the window to move it through time, or press outside it to start a new one.",
        None => "Press and drag across the bars to look at that stretch, then drag it along to watch it change.",
    };
    page = page.child(panel(
        t,
        width,
        "Over time",
        (!subtitle.is_empty()).then_some(subtitle),
        vec![toggle(t, "Hours", hours, Action::StatsMetric(0, false)), toggle(t, "Projects", !hours, Action::StatsMetric(0, true))],
        col()
            .child(bar_chart(s, t, heat, TIMELINE, bars, chart_w, 170.0, 1, &format, values, st.window))
            .maybe(buckets.len() > 1, |el| el.child(text(hint, style(10.5, 400, t.muted_foreground.alpha(0.55))).mt(6.0))),
    ));
    page = page.child(tiles(t, f, width));

    match scale {
        Scale::Short => {
            page = page.child(project_log(st, t, heat, stats, width));
            // When in the day each one was started, as plain hours: a week's projects spread
            // over a 7-by-24 grid is a few lonely squares.
            let bars: Vec<Bar> = (0..24).map(|h| Bar { label: stats::hour_label(h), caption: format!("{} – {}", stats::hour_label(h), stats::hour_label((h + 1) % 24)), value: stats.hour[h] as f64 }).collect();
            let peak = (0..24).max_by_key(|h| (stats.hour[*h], std::cmp::Reverse(*h))).unwrap_or(0);
            let count = |v: f64| format!("{}", v.round());
            page = page.child(panel(
                t,
                width,
                "When you start",
                (stats.dated > 0).then(|| format!("Most often around {}", stats::hour_label(peak))),
                vec![],
                bar_chart(s, t, heat, HOUR_BARS, bars, chart_w, 130.0, 3, &|v| plural(v.round() as u32, "project"), Some(&count), None),
            ));
        }
        Scale::Medium | Scale::Long => {
            if scale == Scale::Long && stats.years.len() >= 2 {
                page = page.child(by_year(st, t, heat, stats, width));
            }
            // A calendar per year is the right picture of one year and a wall of squares for
            // nine; past that, "By year" and "Over time" are the overview.
            if stats.span_days <= 400 {
                page = page.child(calendar_panel(s, t, heat, f, width));
            }
            page = page.child(start_heatmap(s, t, heat, stats, width));
            page = page.child(top_projects(st, t, heat, stats, width, if scale == Scale::Long { 10 } else { 8 }));
            let bars: Vec<Bar> = stats.histogram.iter().map(|(l, c)| Bar { label: l.replace('–', "-"), caption: l.to_string(), value: *c as f64 }).collect();
            let count = |v: f64| format!("{}", v.round());
            page = page.child(panel(
                t,
                width,
                "Time per project",
                Some("How long a single project stays open, in total".into()),
                vec![],
                bar_chart(s, t, heat, HISTOGRAM, bars, chart_w, 150.0, 1, &|v| plural(v.round() as u32, "project"), Some(&count), None),
            ));
        }
    }
    page
}

/// Every project in a short range, newest first, each with what its .flp records.
fn project_log(st: &StatsState, t: &Theme, heat: &Rc<Vec<[u8; 4]>>, stats: &Stats, width: f32) -> El<Action> {
    const SHOWN: usize = 60;
    let muted = t.muted_foreground;
    let max = stats.projects.iter().map(|p| p.capped_hours).fold(1e-6, f64::max);
    let wide = width >= 640.0;
    let mut list = col().gap(2.0);
    for (i, p) in stats.projects.iter().take(SHOWN).enumerate() {
        let started = p.created.and_then(crate::localtime::date_time).map(|d| format!("started {d}")).unwrap_or_else(|| "no start date".into());
        let saved = crate::localtime::date(p.saved).map(|d| format!("saved {d}")).unwrap_or_default();
        let details = [p.folder.as_str(), started.as_str(), saved.as_str()].iter().filter(|s| !s.is_empty()).copied().collect::<Vec<_>>().join(" · ");
        list = list.child(
            div()
                .h(38.0)
                .px(8.0)
                .items_center()
                .gap(12.0)
                .rounded(6.0)
                .hover_bg(t.accent)
                .on(Action::StatsOpen(i))
                .child(col().min_w(0.0).grow().child(text(p.name.clone(), style(12.5, 500, t.foreground)).min_w(0.0)).child(text(details, style(10.5, 400, muted.alpha(0.75))).min_w(0.0)))
                .child(div().w(62.0).shrink0().justify_end().child(text(p.bpm.map_or(String::new(), |b| format!("{} BPM", b.round())), tnum(11.0, 400, muted))))
                .maybe(wide, |el| el.child(div().w(52.0).shrink0().justify_end().child(text(crate::columns::size(p.size), tnum(11.0, 400, muted.alpha(0.7))))))
                .child(meter(st, t, heat, key(LOG_METERS, i), p.capped_hours / max, if wide { 120.0 } else { 48.0 }))
                .child(time_cell(t, p)),
        );
    }
    let more = stats.projects.len().saturating_sub(SHOWN);
    if more > 0 {
        list = list.child(text(format!("and {} more - slice a shorter stretch to see them", thousands(more as i64)), style(11.0, 400, muted.alpha(0.6))).mt(4.0).ml(8.0));
    }
    panel(t, width, "Projects", Some(format!("{}, newest first. Click one to find it in the library.", plural(stats.projects.len() as u32, "project"))), vec![], list)
}

/// The longest projects of a longer range.
fn top_projects(st: &StatsState, t: &Theme, heat: &Rc<Vec<[u8; 4]>>, stats: &Stats, width: f32, count: usize) -> El<Action> {
    let muted = t.muted_foreground;
    // By the time FL Studio recorded. The capped figure is right for totals and wrong here:
    // every long project is cut to the same fence, so a top ten ranked by it was ten ties.
    let mut order: Vec<(usize, &Project)> = stats.projects.iter().enumerate().collect();
    order.sort_by(|a, b| b.1.hours.total_cmp(&a.1.hours));
    let max = order.first().map_or(1e-6, |(_, p)| p.hours.max(1e-6));
    let mut list = col().gap(2.0);
    for (rank, (index, p)) in order.into_iter().take(count).enumerate() {
        let started = p.created.map(|c| format_day(c, true, false)).unwrap_or_default();
        let details = [p.folder.as_str(), started.as_str()].iter().filter(|s| !s.is_empty()).copied().collect::<Vec<_>>().join(" · ");
        list = list.child(
            div()
                .h(38.0)
                .px(8.0)
                .items_center()
                .gap(12.0)
                .rounded(6.0)
                .hover_bg(t.accent)
                .on(Action::StatsOpen(index))
                .child(div().w(18.0).shrink0().justify_end().child(text(format!("{}", rank + 1), tnum(11.0, 500, muted.alpha(0.6)))))
                .child(col().min_w(0.0).grow().child(text(p.name.clone(), style(12.5, 500, t.foreground)).min_w(0.0)).child(text(details, style(10.5, 400, muted.alpha(0.75))).min_w(0.0)))
                .child(div().w(62.0).shrink0().justify_end().child(text(p.bpm.map_or(String::new(), |b| format!("{} BPM", b.round())), tnum(11.0, 400, muted))))
                .child(meter(st, t, heat, key(TOP_METERS, rank), p.hours / max, if width >= 640.0 { 140.0 } else { 48.0 }))
                .child(div().w(84.0).shrink0().justify_end().child(text(format_hours(p.hours), tnum(12.0, 500, t.foreground)))),
        );
    }
    panel(t, width, "Most worked on", Some("By how long FL Studio had each one open. Click one to find it in the library.".into()), vec![], list)
}

/// A project's time as counted, with what FL Studio recorded under it when the cap cut it.
fn time_cell(t: &Theme, p: &Project) -> El<Action> {
    let mut cell = col().w(84.0).shrink0().child(div().justify_end().child(text(format_hours(p.capped_hours), tnum(12.0, 500, t.foreground))));
    if p.hours > p.capped_hours + 1.0 / 60.0 {
        cell = cell.child(div().justify_end().child(text(format!("{} open", format_hours(p.hours)), tnum(10.0, 400, t.muted_foreground.alpha(0.6)))));
    }
    cell
}

/// A short horizontal bar, `share` of its width filled with the ramp at that height.
fn meter(st: &StatsState, t: &Theme, heat: &Rc<Vec<[u8; 4]>>, id: u64, share: f64, width: f32) -> El<Action> {
    let share = st.ease(id, share.clamp(0.0, 1.0) as f32);
    div()
        .w(width)
        .h(6.0)
        .shrink0()
        .rounded(3.0)
        .bg(t.muted_foreground.alpha(0.12))
        .maybe(share > 0.0, |el| el.child(div().w((width * share).max(3.0)).h(6.0).rounded(3.0).bg(ramp_at(heat, 0.25 + share * 0.75))))
}

/// The years side by side, each opening itself: a bar chart of two or three fat columns said
/// less than a row per year with its numbers written out.
fn by_year(st: &StatsState, t: &Theme, heat: &Rc<Vec<[u8; 4]>>, stats: &Stats, width: f32) -> El<Action> {
    let muted = t.muted_foreground;
    let max = stats.years.iter().map(|(_, c, _)| *c).max().unwrap_or(1).max(1) as f64;
    let track = (width - 26.0 - 16.0 - 48.0 - 96.0 - 80.0 - 36.0).max(60.0);
    let mut list = col().gap(2.0);
    for (year, count, hours) in stats.years.iter().rev() {
        list = list.child(
            div()
                .h(28.0)
                .px(8.0)
                .items_center()
                .gap(12.0)
                .rounded(6.0)
                .hover_bg(t.accent)
                .on(Action::StatsYear(*year))
                .child(div().w(48.0).shrink0().child(text(year.to_string(), tnum(12.0, 500, t.foreground))))
                .child(meter(st, t, heat, key(YEAR_METERS, *year as usize), *count as f64 / max, track))
                .child(div().w(96.0).shrink0().justify_end().child(text(plural(*count, "project"), tnum(11.5, 400, muted))))
                .child(div().w(80.0).shrink0().justify_end().child(text(format_hours(*hours), tnum(11.5, 500, t.foreground)))),
        );
    }
    panel(t, width, "By year", Some("Click a year to open it.".into()), vec![], list)
}

/// A calendar per year: every day a square, so a streak and a lull both show.
fn calendar_panel(s: &State, t: &Theme, heat: &Rc<Vec<[u8; 4]>>, f: &Figures, width: f32) -> El<Action> {
    let st = &s.stats;
    let stats = &f.stats;
    let chart_w = width - 26.0;
    let bounds = match stats.range {
        Some(r) => Some(r),
        None => stats.first_created.zip(stats.last_created).map(|(a, b)| (crate::localtime::start_of_day(a), crate::localtime::start_of_day(b))),
    };
    let days = bounds.map(|(a, b)| stats::days_in_range(&stats.daily, a, b)).unwrap_or_default();
    let (count, hours_total) = days.iter().fold((0u32, 0.0), |(c, h), d| (c + d.count, h + d.hours));
    let activity_hours = st.activity_hours;
    let format_activity = move |v: f64| if activity_hours { format_hours(v) } else { plural(v.round() as u32, "project") };
    let blocks: Vec<(i64, stats::Calendar)> = stats::split_by_year(&days).into_iter().map(|(y, d)| (y, stats::calendar(&d, activity_hours))).collect();
    let columns = blocks.iter().map(|(_, c)| c.column_labels.len()).max().unwrap_or(1).max(1);
    let max = days.iter().map(|d| if activity_hours { d.hours } else { d.count as f64 }).fold(1.0, f64::max);
    let mut stack = col().gap(16.0);
    for (index, (year, cal)) in blocks.iter().enumerate() {
        let rows: Vec<Vec<Option<f64>>> = cal.rows.to_vec();
        let cells = cal.cells.clone();
        let labels: Vec<String> = cal.column_labels.iter().map(|l| l.to_string()).collect();
        let row_labels: Vec<String> = WEEKDAY_NAMES.iter().enumerate().map(|(i, n)| if i % 2 == 0 { n.to_string() } else { String::new() }).collect();
        let title = move |r: usize, c: usize| cells[r].get(c).copied().flatten().map_or(String::new(), |ms| format_day(ms, true, true));
        let spec = Heat { rows, row_labels, column_labels: labels, label_every: 1, row_label_width: 24.0, cell_height: 13.0, square: Some((22.0, columns)), scale_max: Some(max), sqrt: true, legend: index == 0, left_labels: true };
        let mut block = col().gap(4.0);
        if blocks.len() > 1 {
            block = block.child(text(year.to_string(), tnum(11.0, 500, t.muted_foreground)));
        }
        stack = stack.child(block.child(heatmap(s, t, heat, CALENDAR + index as u8, spec, chart_w, &title, &|v| format_activity(v))));
    }
    panel(
        t,
        width,
        "Day by day",
        Some(format!("{} · {} across {}", plural(count, "project"), format_hours(hours_total), f.label)),
        vec![toggle(t, "Projects", !activity_hours, Action::StatsMetric(1, false)), toggle(t, "Hours", activity_hours, Action::StatsMetric(1, true))],
        stack,
    )
}

fn start_heatmap(s: &State, t: &Theme, heat: &Rc<Vec<[u8; 4]>>, stats: &Stats, width: f32) -> El<Action> {
    let peak_hour = (0..24).max_by_key(|h| (stats.hour[*h], std::cmp::Reverse(*h))).unwrap_or(0);
    let peak_day = (0..7).max_by_key(|d| (stats.weekday[*d], std::cmp::Reverse(*d))).unwrap_or(0);
    let spec = Heat {
        rows: stats.heat.iter().map(|r| r.iter().map(|v| Some(*v as f64)).collect()).collect(),
        row_labels: WEEKDAY_NAMES.iter().map(|n| n.to_string()).collect(),
        column_labels: (0..24).map(stats::hour_label).collect(),
        label_every: 3,
        row_label_width: 26.0,
        cell_height: 13.0,
        square: None,
        scale_max: None,
        sqrt: false,
        legend: true,
        left_labels: false,
    };
    let hour_title = |r: usize, c: usize| format!("{} · {}", WEEKDAY_NAMES[r], stats::hour_label(c));
    panel(
        t,
        width,
        "When you start projects",
        Some(if stats.dated > 0 { format!("Peak: {} around {}", WEEKDAY_NAMES[peak_day], stats::hour_label(peak_hour)) } else { "No dated projects in this range".into() }),
        vec![],
        heatmap(s, t, heat, START_HEAT, spec, width - 26.0, &hour_title, &|v| plural(v.round() as u32, "project")),
    )
}

fn music_panels(mut page: El<Action>, s: &State, t: &Theme, f: &Figures, heat: &Rc<Vec<[u8; 4]>>, width: f32) -> El<Action> {
    let music = &f.music;
    let chart_w = width - 26.0;
    let files = |v: f64| plural(v.round() as u32, "file");
    let empty = |what: &str, noun: &str| div().h(60.0).items_center().justify_center().child(text(format!("No {noun} with a {what} in {}.", f.label), style(11.5, 400, t.muted_foreground.alpha(0.6))));

    // A handful of projects spread along a one-BPM axis is a row of lone ticks: below a
    // few dozen, tempos and keys are lists of what was used, side by side.
    if scale_of(f.stats.span_days) == Scale::Short || music.with_tempo < 25 {
        let two = width >= 240.0 * 2.0 + 12.0;
        let half = if two { (width - 12.0) / 2.0 } else { width };
        let tempos: Vec<(String, u32)> = music.tempos.iter().take(8).map(|(b, c)| (format!("{b} BPM"), *c)).collect();
        let keys: Vec<(String, u32)> = music.keys.iter().take(8).cloned().collect();
        let a = panel(
            t,
            half,
            "Tempos",
            music.median_bpm.map(|m| format!("median {} BPM", m.round())),
            vec![],
            if tempos.is_empty() { empty("tempo", "projects") } else { ranked(&s.stats, t, heat, TEMPOS, &tempos, half - 26.0, "project") },
        );
        let b = panel(t, half, "Keys", Some("counted as relative pairs".into()), vec![], if keys.is_empty() { empty("key", "tracks") } else { ranked(&s.stats, t, heat, KEYS, &keys, half - 26.0, "track") });
        return page.child(if two { div().gap(12.0).items_start().child(a).child(b) } else { col().gap(12.0).child(a).child(b) });
    }

    let top: Vec<String> = music.tempos.iter().take(3).map(|(b, _)| b.to_string()).collect();
    let subtitle = format!(
        "{} across {}{}{}",
        plural(music.with_tempo as u32, "project"),
        f.label,
        music.median_bpm.map_or(String::new(), |m| format!(" · median {} BPM", m.round())),
        if top.is_empty() { String::new() } else { format!(" · most often {} BPM", top.join(", ")) }
    );
    let body = if music.histogram.len() > 1 {
        let bars = music.histogram.iter().map(|(b, c)| Bar { label: b.to_string(), caption: format!("{b} BPM"), value: *c as f64 }).collect();
        bar_chart(s, t, heat, TEMPOS, bars, chart_w, 170.0, 10, &files, None, None)
    } else {
        empty("tempo", "projects")
    };
    page = page.child(panel(t, width, "Tempos you write at", Some(subtitle), vec![], body));

    let top_key = music.keys.first().map(|(k, _)| k.clone()).unwrap_or_default();
    let subtitle = if music.with_key > 0 {
        format!(
            "{} of {} tracks across {}, counted as relative pairs{}",
            thousands(music.with_key as i64),
            thousands(music.audio as i64),
            f.label,
            if top_key.is_empty() { String::new() } else { format!(" · most often {top_key}") }
        )
    } else {
        format!("Counted as relative pairs, across {}", f.label)
    };
    let body = if music.with_key > 0 {
        let bars = music.key_wheel.iter().map(|(k, c)| Bar { label: k.clone(), caption: k.clone(), value: *c as f64 }).collect();
        let count = |v: f64| format!("{}", v.round());
        bar_chart(s, t, heat, KEYS, bars, chart_w, 170.0, 1, &files, Some(&count), None)
    } else {
        empty("key", "tracks")
    };
    page.child(panel(t, width, "Keys you write in", Some(subtitle), vec![], body))
}

/// A short ranking: the label, a meter, the count.
fn ranked(st: &StatsState, t: &Theme, heat: &Rc<Vec<[u8; 4]>>, id: u8, items: &[(String, u32)], width: f32, noun: &str) -> El<Action> {
    let max = items.iter().map(|(_, c)| *c).max().unwrap_or(1).max(1) as f64;
    let mut list = col().gap(4.0);
    for (index, (label, count)) in items.iter().enumerate() {
        list = list.child(
            div()
                .h(22.0)
                .items_center()
                .gap(10.0)
                .child(div().w(70.0).shrink0().child(text(label.clone(), tnum(12.0, 500, t.foreground))))
                .child(meter(st, t, heat, key(RANKED_METERS, (id as usize) << 8 | index), *count as f64 / max, (width - 70.0 - 80.0 - 20.0).max(40.0)))
                .child(div().w(80.0).shrink0().justify_end().child(text(plural(*count, noun), tnum(11.0, 400, t.muted_foreground)))),
        );
    }
    list
}

/* ------------------------------------------------------------------ pieces */

/// `leading-relaxed`.
fn relaxed(size: f32, color: Rgba) -> TextStyle {
    TextStyle { line_height: size * 1.625, ..style(size, 400, color) }
}

fn note(t: &Theme, lines: &[String]) -> El<Action> {
    let mut body = col().min_w(0.0).grow();
    for line in lines {
        body = body.child(text(line.clone(), relaxed(NOTE_STYLE_SIZE, t.muted_foreground.alpha(0.6))));
    }
    div().items_start().gap(6.0).child(icon("info", 12.0, t.muted_foreground.alpha(0.6)).mt(3.0)).child(body)
}

/// The ghost toggle the page uses for every choice: the selected one is the only coloured
/// thing in the row.
fn toggle(t: &Theme, label: &str, active: bool, action: Action) -> El<Action> {
    div()
        .h(20.0)
        .px(6.0)
        .items_center()
        .rounded(6.0)
        .maybe(active, |el| el.bg(t.secondary))
        .maybe(!active, |el| el.hover_bg(t.accent))
        .on(action)
        .child(text(label.to_string(), style(11.0, 500, if active { t.primary } else { t.muted_foreground })))
}

fn panel(t: &Theme, width: f32, title: &str, subtitle: Option<String>, actions: Vec<El<Action>>, body: El<Action>) -> El<Action> {
    let mut heading = col().min_w(0.0).grow().child(text(title.to_string(), style(12.5, 500, t.foreground)));
    if let Some(sub) = subtitle {
        heading = heading.child(text(sub, style(11.0, 400, t.muted_foreground.alpha(0.7))));
    }
    col()
        .w(width)
        .rounded(8.0)
        .border(t.border, 1.0)
        .bg(t.card.alpha(0.4))
        .p(12.0)
        .child(div().mb(10.0).items_start().justify_between().gap(8.0).child(heading).child(div().shrink0().items_center().gap(4.0).children(actions)))
        .child(body)
}

fn axis(t: &Theme) -> TextStyle {
    TextStyle { line_height: 12.0, ..style(9.0, 400, t.muted_foreground.alpha(0.7)) }
}

/// A 9px label whose baseline sits at `baseline`, centred on `x`, or held inside `[0, width]`
/// when centring would push it out - the SVG `text-anchor` the charts choose per label.
fn label_at(t: &Theme, label: &str, x: f32, baseline: f32, style: TextStyle, anchor: Anchor) -> El<Action> {
    const BOX: f32 = 90.0;
    let top = baseline - 9.5;
    let el = text(label.to_string(), style);
    let _ = t;
    match anchor {
        Anchor::Start => div().absolute(x, top).w(BOX).child(el),
        Anchor::End => div().absolute(x - BOX, top).w(BOX).justify_end().child(el),
        Anchor::Middle => div().absolute(x - BOX / 2.0, top).w(BOX).justify_center().child(el),
    }
}

#[derive(Clone, Copy)]
enum Anchor {
    Start,
    Middle,
    End,
}

/// The tooltip a chart shows over the item under the pointer.
fn tooltip(t: &Theme, x: f32, y: f32, width: f32, title: String, value: String) -> El<Action> {
    let flip = x > width - 120.0;
    let el = col()
        .rounded(6.0)
        .border(t.border, 1.0)
        .bg(t.popover)
        .px(8.0)
        .py(4.0)
        .shadow(4.0, 12.0, 0.3)
        .child(text(title, style(11.0, 500, t.popover_foreground)))
        .child(text(value, style(11.0, 400, t.muted_foreground)));
    let top = (y - 30.0).max(0.0);
    if flip { el.absolute_right(width - x + 10.0, top) } else { el.absolute(x + 10.0, top) }
}

fn ramp_at(heat: &[[u8; 4]], t: f32) -> Rgba {
    let at = ((t.clamp(0.0, 1.0)) * 255.0).round() as usize;
    heat.get(at).map_or(Rgba::rgb8(255, 120, 40), |c| Rgba::rgb8(c[0], c[1], c[2]))
}

/// Twelve stops of the ramp from `bottom` (quiet) up to `top` (loud), in device pixels.
fn ramp_shader(heat: &[[u8; 4]], bottom: f32, top: f32, opacity: impl Fn(f32) -> f32) -> Option<resvg::tiny_skia::Shader<'static>> {
    let stops: Vec<GradientStop> = (0..12)
        .map(|i| {
            let t = i as f32 / 11.0;
            GradientStop::new(t, ramp_at(heat, t).alpha(opacity(t)).skia())
        })
        .collect();
    LinearGradient::new(Point::from_xy(0.0, bottom), Point::from_xy(0.0, top), stops, SpreadMode::Pad, Transform::identity())
}

fn grid_color(t: &Theme) -> Rgba {
    t.muted_foreground.alpha(0.18)
}

fn hline(pm: &mut PixmapMut, x0: f32, x1: f32, y: f32, color: Rgba, scale: f32) {
    let mut pb = PathBuilder::new();
    let y = (y).floor() + 0.5 * scale.max(1.0).min(1.0);
    pb.move_to(x0, y);
    pb.line_to(x1, y);
    if let Some(path) = pb.finish() {
        let mut paint = Paint::default();
        paint.set_color(color.skia());
        paint.anti_alias = true;
        pm.stroke_path(&path, &paint, &Stroke { width: scale, ..Stroke::default() }, Transform::identity(), None);
    }
}

/* ------------------------------------------------------------------ bars */

pub struct Bar {
    pub label: String,
    pub caption: String,
    pub value: f64,
}

/// Bars over one gradient. `values` writes each bar's number above it where there is room;
/// `band` marks the bars a drag is across, first to current in either order.
#[allow(clippy::too_many_arguments)]
fn bar_chart(
    s: &State,
    t: &Theme,
    heat: &Rc<Vec<[u8; 4]>>,
    id: u8,
    bars: Vec<Bar>,
    width: f32,
    height: f32,
    label_every: usize,
    format: &dyn Fn(f64) -> String,
    values: Option<&dyn Fn(f64) -> String>,
    band: Option<(usize, usize)>,
) -> El<Action> {
    let n = bars.len();
    let slot = if n > 0 { width / n as f32 } else { width };
    let values = values.filter(|_| slot >= 16.0);
    let (pad_bottom, pad_top) = (18.0f32, if values.is_some() { 16.0f32 } else { 6.0f32 });
    let plot_h = height - pad_bottom - pad_top;
    let max = bars.iter().map(|b| b.value).fold(0.0, f64::max).max(1e-9);
    let bar_w = (slot * 0.72).clamp(3.0, 44.0);
    s.stats.geoms.borrow_mut().insert(id, Geom::Bars { n, width });
    let hover = s.stats.hover.filter(|(h, _)| *h == id).map(|(_, i)| i).filter(|i| *i < n);
    let st = &s.stats;
    let geometry: Vec<(f32, f32, f32)> = bars
        .iter()
        .enumerate()
        .map(|(i, b)| {
            let share = st.ease(key(id, i), (b.value / max) as f32);
            let h = (share * plot_h).max(if b.value > 0.0 { 2.0 } else { 0.0 });
            (i as f32 * slot + (slot - bar_w) / 2.0, pad_top + plot_h - h, h)
        })
        .collect();
    let (grid, heat_p, selected) = (grid_color(t), heat.clone(), t.primary.alpha(0.14));
    // The window's edges glide between bars rather than snapping, in slots.
    let band = band.map(|(a, b)| (a.min(b), a.max(b))).filter(|(_, b)| *b < n).map(|(a, b)| {
        let (edge_a, edge_b) = (key(WINDOW_EDGES, id as usize * 2), key(WINDOW_EDGES, id as usize * 2 + 1));
        // A window appearing starts where it is rather than sliding in from the left.
        if !st.anim.borrow().contains_key(&edge_a) {
            st.anim.borrow_mut().insert(edge_a, a as f32 / n as f32);
            st.anim.borrow_mut().insert(edge_b, (b + 1) as f32 / n as f32);
        }
        (st.ease(edge_a, a as f32 / n as f32) * width, st.ease(edge_b, (b + 1) as f32 / n as f32) * width)
    });
    if band.is_none() {
        let mut anim = st.anim.borrow_mut();
        anim.remove(&key(WINDOW_EDGES, id as usize * 2));
        anim.remove(&key(WINDOW_EDGES, id as usize * 2 + 1));
    }
    let hover = hover.filter(|_| st.scrub.is_none() || id != TIMELINE);
    let (hovered_bar, highlight) = (hover, t.foreground.alpha(0.06));
    let (dim, edge) = (t.background.alpha(0.62), t.primary.alpha(0.75));
    let shapes = geometry.clone();
    let painter = Rc::new(move |pm: &mut PixmapMut, r: [f32; 4], scale: f32| {
        let (ox, oy) = (r[0], r[1]);
        let fill = |pm: &mut PixmapMut, x0: f32, x1: f32, color: Rgba| {
            crate::ui::tree::fill_rect(pm, [(ox / scale) + x0, (oy / scale) + pad_top - 2.0, (ox / scale) + x1, (oy / scale) + pad_top + plot_h], [f32::MIN, f32::MIN, f32::MAX, f32::MAX], 4.0, color, scale);
        };
        if let Some((a, b)) = band {
            fill(pm, a, b, selected);
        } else if let Some(i) = hovered_bar {
            fill(pm, i as f32 * slot, (i + 1) as f32 * slot, highlight);
        }
        hline(pm, ox, ox + width * scale, oy + (pad_top + plot_h) * scale, grid, scale);
        let Some(shader) = ramp_shader(&heat_p, oy + (pad_top + plot_h) * scale, oy + pad_top * scale, |_| 0.92) else { return };
        let mut pb = PathBuilder::new();
        for &(x, y, h) in &shapes {
            if h <= 0.0 {
                continue;
            }
            let (x, y, w, h) = (ox + x * scale, oy + y * scale, bar_w * scale, h * scale);
            let radius = (4.0 * scale).min(w / 2.0).min(h);
            pb.move_to(x, y + h);
            pb.line_to(x, y + radius);
            pb.quad_to(x, y, x + radius, y);
            pb.line_to(x + w - radius, y);
            pb.quad_to(x + w, y, x + w, y + radius);
            pb.line_to(x + w, y + h);
            pb.close();
        }
        if let Some(path) = pb.finish() {
            let paint = Paint { shader, anti_alias: true, ..Paint::default() };
            pm.fill_path(&path, &paint, FillRule::Winding, Transform::identity(), None);
        }
        // Outside the window is pushed back, and the window's edges drawn as handles.
        if let Some((a, b)) = band {
            let shade = |pm: &mut PixmapMut, x0: f32, x1: f32| {
                if x1 - x0 > 0.5 {
                    crate::ui::tree::fill_rect(pm, [(ox / scale) + x0, (oy / scale), (ox / scale) + x1, (oy / scale) + pad_top + plot_h], [f32::MIN, f32::MIN, f32::MAX, f32::MAX], 0.0, dim, scale);
                }
            };
            shade(pm, 0.0, a);
            shade(pm, b, width);
            for x in [a, b] {
                crate::ui::tree::fill_rect(pm, [(ox / scale) + x - 1.0, (oy / scale) + pad_top - 2.0, (ox / scale) + x + 1.0, (oy / scale) + pad_top + plot_h], [f32::MIN, f32::MIN, f32::MAX, f32::MAX], 1.0, edge, scale);
            }
        }
    });
    let mut chart = div().w(width).h(height).child(paint(painter).absolute(0.0, 0.0).size(width, height).on(Action::Chart(id)));
    // Labels already thinned by the caller (empty strings) are drawn as given; otherwise
    // widened until they fit, the caller's `label_every` being a minimum.
    let sparse = bars.iter().any(|b| b.label.is_empty());
    let longest = bars.iter().map(|b| b.label.chars().count()).max().unwrap_or(0) as f32;
    let fit = ((width / (longest * 5.6 + 10.0)).floor() as usize).max(1);
    let step = if sparse || n == 0 || width <= 0.0 { 1 } else { label_every.max((n as f32 / fit as f32 / label_every as f32).ceil() as usize * label_every) };
    for (i, bar) in bars.iter().enumerate() {
        if bar.label.is_empty() || i % step.max(1) != 0 {
            continue;
        }
        let centre = i as f32 * slot + slot / 2.0;
        let half = bar.label.chars().count() as f32 * 5.6 / 2.0;
        let (x, anchor) = if centre - half < 0.0 {
            (0.0, Anchor::Start)
        } else if centre + half > width {
            (width, Anchor::End)
        } else {
            (centre, Anchor::Middle)
        };
        chart = chart.child(label_at(t, &bar.label, x, height - 5.0, axis(t), anchor));
    }
    if let Some(short) = values {
        for (i, bar) in bars.iter().enumerate() {
            if bar.value <= 0.0 {
                continue;
            }
            let (x, y, _) = geometry[i];
            let label_style = TextStyle { line_height: 12.0, ..tnum(9.5, 500, t.foreground.alpha(0.8)) };
            chart = chart.child(label_at(t, &short(bar.value), x + bar_w / 2.0, y - 4.0, label_style, Anchor::Middle));
        }
    }
    if let Some(i) = hover {
        let (x, y, _) = geometry[i];
        chart = chart.child(tooltip(t, x + bar_w / 2.0, y, width, bars[i].caption.clone(), format(bars[i].value)));
    }
    chart
}

/* ------------------------------------------------------------------ heatmap */

struct Heat {
    rows: Vec<Vec<Option<f64>>>,
    row_labels: Vec<String>,
    column_labels: Vec<String>,
    label_every: usize,
    row_label_width: f32,
    cell_height: f32,
    /// Square cells no wider than the first, sized as if there were the second's columns -
    /// so every year's calendar shares one cell size.
    square: Option<(f32, usize)>,
    scale_max: Option<f64>,
    sqrt: bool,
    legend: bool,
    left_labels: bool,
}

fn heatmap(s: &State, t: &Theme, heat: &Rc<Vec<[u8; 4]>>, id: u8, h: Heat, width: f32, title: &dyn Fn(usize, usize) -> String, format: &dyn Fn(f64) -> String) -> El<Action> {
    let cols = h.rows.first().map_or(h.column_labels.len(), Vec::len).max(1);
    let max = h.scale_max.unwrap_or_else(|| h.rows.iter().flatten().flatten().copied().fold(0.0, f64::max)).max(1.0);
    let gap = 2.0f32;
    let (cell_w, cell_h) = match h.square {
        Some((max_w, size_columns)) => {
            let fitted = ((width - h.row_label_width) / size_columns.max(1) as f32).floor() - 2.0;
            let size = fitted.min(max_w).max(4.0);
            (size, size)
        }
        None => ((width - h.row_label_width - cols as f32 * gap) / cols as f32, h.cell_height),
    };
    // The row's 10px label is 15px tall, so a short cell sits centred in a taller row.
    let row_h = cell_h.max(15.0);
    let left = h.row_label_width + gap;
    let (pitch_x, pitch_y) = (cell_w + gap, row_h + gap);
    s.stats.geoms.borrow_mut().insert(id, Geom::Grid { rows: h.rows.len(), cols, left, pitch_x, pitch_y });
    let hover = s.stats.hover.filter(|(g, _)| *g == id).map(|(_, i)| (i / cols, i % cols));
    let grid_h = h.rows.len() as f32 * pitch_y - gap;
    let empty = t.muted_foreground.alpha(0.08);
    let sqrt = h.sqrt;
    let shaped = move |i: f64| if sqrt { i.max(0.0).sqrt() } else { i } as f32;
    let heat_p = heat.clone();
    let color = move |intensity: f64| {
        let t = shaped(intensity);
        ramp_at(&heat_p, t).alpha(0.38 + t * 0.62)
    };
    // Each cell's intensity, eased: the weekly pattern shifting as a window moves is the thing
    // to see, and cells blinking between colours hide it.
    let st = &s.stats;
    let rows: Vec<Vec<Option<f64>>> = h
        .rows
        .iter()
        .enumerate()
        .map(|(ri, row)| row.iter().enumerate().map(|(ci, v)| v.map(|v| st.ease(key(id, ri * cols + ci), (v / max) as f32) as f64)).collect())
        .collect();
    let cell_color = color.clone();
    let painter = Rc::new(move |pm: &mut PixmapMut, r: [f32; 4], scale: f32| {
        for (ri, row) in rows.iter().enumerate() {
            for (ci, value) in row.iter().enumerate() {
                let Some(value) = value else { continue };
                let fill = if *value < 0.002 { empty } else { cell_color(*value) };
                let x = r[0] + (left + ci as f32 * pitch_x) * scale;
                let y = r[1] + (ri as f32 * pitch_y + (row_h - cell_h) / 2.0) * scale;
                crate::ui::tree::fill_rect(pm, [x / scale, y / scale, x / scale + cell_w, y / scale + cell_h], [f32::MIN, f32::MIN, f32::MAX, f32::MAX], 2.0, fill, scale);
            }
        }
    });
    let mut grid = div().w(width).h(grid_h).child(paint(painter).absolute(0.0, 0.0).size(width, grid_h).on(Action::Chart(id)));
    for (ri, label) in h.row_labels.iter().enumerate() {
        grid = grid.child(div().absolute(0.0, ri as f32 * pitch_y + (row_h - 15.0) / 2.0).w(h.row_label_width).child(text(label.clone(), style(10.0, 400, t.muted_foreground.alpha(0.7)))));
    }
    let mut labels = div().w(width).h(13.5).mt(2.0);
    for (ci, label) in h.column_labels.iter().enumerate() {
        if label.is_empty() || ci % h.label_every.max(1) != 0 {
            continue;
        }
        let x = left + ci as f32 * pitch_x;
        let el = text(label.clone(), TextStyle { line_height: 13.5, ..style(9.0, 400, t.muted_foreground.alpha(0.5)) });
        labels = labels.child(if h.left_labels { div().absolute(x, 0.0).w(60.0).child(el) } else { div().absolute(x + cell_w / 2.0 - 30.0, 0.0).w(60.0).justify_center().child(el) });
    }
    let mut out = col().w(width).child(grid).child(labels);
    if h.legend {
        let mut legend = div().mt(8.0).justify_end().items_center().gap(6.0).child(text("less", style(10.0, 400, t.muted_foreground.alpha(0.6))));
        for step in [0.0, 0.25, 0.5, 0.75, 1.0] {
            legend = legend.child(div().size(14.0, 9.0).rounded(2.0).bg(if step == 0.0 { empty } else { color(step) }));
        }
        out = out.child(legend.child(text("more", style(10.0, 400, t.muted_foreground.alpha(0.6)))));
    }
    if let Some((ri, ci)) = hover {
        if let Some(Some(value)) = h.rows.get(ri).and_then(|r| r.get(ci)) {
            let x = left + ci as f32 * pitch_x + cell_w / 2.0;
            let y = ri as f32 * pitch_y;
            let title = title(ri, ci);
            out = out.child(tooltip(t, x, y, width, if title.is_empty() { format!("{} · {}", h.row_labels[ri], h.column_labels[ci]) } else { title }, format(*value)));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{Scrub, StatsState};

    #[test]
    fn marking_runs_either_way_from_the_press() {
        assert_eq!(StatsState::scrubbed(Scrub::Mark { anchor: 5 }, 9, 20), (5, 9));
        assert_eq!(StatsState::scrubbed(Scrub::Mark { anchor: 5 }, 2, 20), (2, 5));
    }

    #[test]
    fn a_carried_window_keeps_its_width_and_stops_at_the_ends() {
        let carry = Scrub::Carry { grab: 6, from: (4, 8) };
        assert_eq!(StatsState::scrubbed(carry, 9, 20), (7, 11));
        assert_eq!(StatsState::scrubbed(carry, 0, 20), (0, 4));
        assert_eq!(StatsState::scrubbed(carry, 19, 20), (15, 19));
        // A window as wide as the timeline has nowhere to go.
        assert_eq!(StatsState::scrubbed(Scrub::Carry { grab: 3, from: (0, 19) }, 10, 20), (0, 19));
    }
}
