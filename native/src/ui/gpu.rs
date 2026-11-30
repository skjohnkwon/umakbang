//! The window drawn by the graphics card (Settings -> Window -> Hardware acceleration).
//!
//! The element tree is walked exactly as for the CPU renderer (`tree::render_scene`), but
//! instead of painting pixels the walk records a `Scene`: rounded boxes, borders and shadows as
//! signed-distance quads, text as glyphs out of an atlas, icons and images as textures, and the
//! few things only tiny-skia knows how to draw (the visualizers, the charts, a scrollbar's
//! arrows) rasterised on the CPU into textures of their own. One shader draws all of it.
//!
//! Text is the part that has to match to the pixel, and why this is not a general 2D library:
//! the glyphs are DirectWrite's ClearType coverage, three values per pixel, blended per channel
//! through the same correction tables as `text::Blend`. A blend with a different weight per
//! channel is dual-source blending - the shader hands the blender the coverage as a second
//! colour. Where the adapter cannot do that, text falls back to its average coverage.
//!
//! Why it is optional: a GPU device brings the graphics driver into the process, which is most
//! of a hundred megabytes before anything is drawn. The CPU renderer stays the default.

use super::color::Rgba;
use resvg::tiny_skia::{Pixmap, PixmapMut};
use std::collections::HashMap;
use std::future::Future;
use std::rc::Rc;
use winit::window::Window;

/// One quad, every field a vec4 so the layout is the same on every backend.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Inst {
    /// The quad, device pixels: left, top, right, bottom.
    a: [f32; 4],
    /// Pixels outside this (whole device pixels) are not touched.
    b: [f32; 4],
    /// Colour, straight alpha; for a texture, its opacity in `a`.
    c: [f32; 4],
    /// Texture coordinates in texels at the quad's corners, or a pass's source region.
    d: [f32; 4],
    /// The shape a distance is measured to.
    e: [f32; 4],
    /// Kind, corner radius, stroke width or blur, inner radius.
    f: [f32; 4],
    /// The target's size, and a rotation about the quad's centre in radians.
    g: [f32; 4],
}

const FILL: f32 = 0.0;
const STROKE: f32 = 1.0;
const SHADOW: f32 = 2.0;
const GLYPH: f32 = 3.0;
const IMAGE: f32 = 4.0;
const FROST: f32 = 5.0;

/// Which texture a run of quads samples.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Tex {
    Atlas,
    /// An image kept between frames, by its key in `Gpu::images`.
    Image(usize),
    /// A pixmap rasterised for this frame only, by its index in `Scene::rasters`.
    Raster(usize),
}

enum Op {
    Draw { tex: Tex, start: u32, count: u32 },
    /// Blur the region of what is drawn so far, then draw the composite quad over it.
    Frost { region: [u32; 4], index: usize, down: u32, across: u32, composite: u32 },
    Push,
    /// Back to the layer below, compositing the one just finished with this quad.
    Pop { composite: u32, depth: usize },
}

/// Glyphs and icons, packed in rows into one texture and kept between frames.
struct Atlas {
    size: u32,
    map: HashMap<u64, [u32; 4]>,
    /// The current row: where it starts, how tall it is, and how far along it is filled.
    row_y: u32,
    row_h: u32,
    row_x: u32,
    pending: Vec<([u32; 4], Vec<u8>)>,
    /// Something did not fit this frame: everything is thrown out before the next.
    full: bool,
}

impl Atlas {
    fn new(size: u32) -> Atlas {
        Atlas { size, map: HashMap::new(), row_y: 0, row_h: 0, row_x: 0, pending: Vec::new(), full: false }
    }

    fn clear(&mut self) {
        self.map.clear();
        self.row_y = 0;
        self.row_h = 0;
        self.row_x = 0;
        self.pending.clear();
        self.full = false;
    }

    /// Where `key` is, adding it with `pixels()` (RGBA, `w` x `h`) the first time. A pixel of
    /// space around each, so a rotated icon sampled between texels never picks up a neighbour.
    fn place(&mut self, key: u64, w: u32, h: u32, pixels: impl FnOnce() -> Vec<u8>) -> Option<[u32; 4]> {
        if let Some(at) = self.map.get(&key) {
            return Some(*at);
        }
        let (pw, ph) = (w + 2, h + 2);
        if pw > self.size || ph > self.size {
            return None;
        }
        if self.row_x + pw > self.size {
            self.row_y += self.row_h;
            self.row_x = 0;
            self.row_h = 0;
        }
        if self.row_y + ph > self.size {
            self.full = true;
            return None;
        }
        let at = [self.row_x + 1, self.row_y + 1, self.row_x + 1 + w, self.row_y + 1 + h];
        self.row_x += pw;
        self.row_h = self.row_h.max(ph);
        self.pending.push((at, pixels()));
        self.map.insert(key, at);
        Some(at)
    }
}

/// What one frame draws, in order. Recorded by `tree::render_scene`, drawn by `Gpu::finish`.
pub struct Scene {
    pub w: u32,
    pub h: u32,
    insts: Vec<Inst>,
    ops: Vec<Op>,
    atlas: Atlas,
    rasters: Vec<(Pixmap, [f32; 2])>,
    /// Images used this frame, keyed as `Gpu::images` keeps them.
    images: Vec<(usize, Rc<Pixmap>)>,
    frosts: usize,
    depth: usize,
    max_depth: usize,
    layer_rects: Vec<([f32; 4], f32)>,
}

fn snap(r: [f32; 4], scale: f32) -> [f32; 4] {
    r.map(|v| (v * scale).round())
}

fn intersect(a: [f32; 4], b: [f32; 4]) -> [f32; 4] {
    [a[0].max(b[0]), a[1].max(b[1]), a[2].min(b[2]), a[3].min(b[3])]
}

impl Scene {
    fn new() -> Scene {
        Scene { w: 1, h: 1, insts: Vec::new(), ops: Vec::new(), atlas: Atlas::new(2048), rasters: Vec::new(), images: Vec::new(), frosts: 0, depth: 0, max_depth: 0, layer_rects: Vec::new() }
    }

    fn reset(&mut self, w: u32, h: u32) {
        if self.atlas.full {
            self.atlas.clear();
        }
        self.w = w;
        self.h = h;
        self.insts.clear();
        self.ops.clear();
        self.rasters.clear();
        self.images.clear();
        self.frosts = 0;
        self.depth = 0;
        self.max_depth = 0;
        self.layer_rects.clear();
    }

    pub fn whole(&self) -> [f32; 4] {
        [0.0, 0.0, self.w as f32, self.h as f32]
    }

    fn push(&mut self, tex: Tex, mut inst: Inst) {
        inst.g[0] = self.w as f32;
        inst.g[1] = self.h as f32;
        let index = self.insts.len() as u32;
        self.insts.push(inst);
        if let Some(Op::Draw { tex: last, count, .. }) = self.ops.last_mut() {
            if *last == tex {
                *count += 1;
                return;
            }
        }
        self.ops.push(Op::Draw { tex, start: index, count: 1 });
    }

    /// `tree::fill_rect`: a box in logical pixels, cut to `clip`, its corners rounded only
    /// where they are in view.
    pub fn fill_rect(&mut self, r: [f32; 4], clip: [f32; 4], radius: f32, color: Rgba, scale: f32) {
        if color.a <= 0.0 {
            return;
        }
        let inside = r[0] >= clip[0] && r[1] >= clip[1] && r[2] <= clip[2] && r[3] <= clip[3];
        let (shape, radius, bounds) = if inside || radius <= 0.0 {
            // A square box cut by the clip is still a square box: the cut is the shape.
            let shape = snap(if inside { r } else { intersect(r, clip) }, scale);
            (shape, if inside { radius * scale } else { 0.0 }, self.whole())
        } else {
            (snap(r, scale), radius * scale, cut_bounds(r, clip, scale))
        };
        if shape[2] <= shape[0] || shape[3] <= shape[1] {
            return;
        }
        self.push(Tex::Atlas, Inst { a: shape, b: bounds, c: rgba(color), e: shape, f: [FILL, clamp_radius(shape, radius), 0.0, 0.0], ..Inst::default() });
    }

    /// `tree::stroke_rounded`: a border inside the box, as `box-sizing: border-box` draws it.
    pub fn stroke_rounded(&mut self, r: [f32; 4], clip: [f32; 4], radius: f32, width: f32, color: Rgba, scale: f32) {
        if r[2] <= clip[0] || r[0] >= clip[2] || r[3] <= clip[1] || r[1] >= clip[3] || color.a <= 0.0 {
            return;
        }
        let inside = r[0] >= clip[0] && r[1] >= clip[1] && r[2] <= clip[2] && r[3] <= clip[3];
        let half = width * scale / 2.0;
        let outer = snap(r, scale);
        // The CPU path strokes a path inset by half the width at this radius; its outer edge is
        // that radius plus half, its inner edge that radius less half.
        let path = (radius - half).max(0.0) * scale;
        let outer_radius = if path > 0.0 { path + half } else { 0.0 };
        let inner_radius = (path - half).max(0.0);
        let bounds = if inside { self.whole() } else { cut_bounds(r, clip, scale) };
        self.push(Tex::Atlas, Inst { a: outer, b: bounds, c: rgba(color), e: outer, f: [STROKE, clamp_radius(outer, outer_radius), width * scale, inner_radius], ..Inst::default() });
    }

    /// The glass panel's shadow (`tree::soft_shadow`): the box blurred, offset down, black.
    #[allow(clippy::too_many_arguments)]
    pub fn soft_shadow(&mut self, r: [f32; 4], clip: [f32; 4], radius: f32, dy: f32, blur: f32, strength: f32, scale: f32) {
        // The CPU blurs a quarter-size copy with three box passes this wide: a Gaussian of the
        // same spread, at full size, is the same picture without the steps.
        let k = scale / 4.0;
        let pass = ((blur / 2.0) * k / 3.0).round().max(1.0);
        let sigma = 4.0 * (pass * (pass + 1.0)).sqrt();
        let shape = [r[0] * scale, (r[1] + dy) * scale, r[2] * scale, (r[3] + dy) * scale];
        let reach = blur * scale;
        let quad = [shape[0] - reach, shape[1] - reach, shape[2] + reach, shape[3] + reach];
        let c = intersect([quad[0] / scale, quad[1] / scale, quad[2] / scale, quad[3] / scale], clip).map(|v| v * scale);
        let bounds = [c[0].floor(), c[1].floor(), c[2].ceil(), c[3].ceil()];
        self.push(Tex::Atlas, Inst { a: quad, b: bounds, c: [0.0, 0.0, 0.0, strength], e: shape, f: [SHADOW, clamp_radius(shape, radius * scale), sigma, 0.0], ..Inst::default() });
    }

    /// Frosted glass (`tree::frost`): what is drawn so far under `r`, blurred and put back
    /// through its rounded shape.
    pub fn frost(&mut self, r: [f32; 4], clip: [f32; 4], radius: f32, blur: f32, scale: f32) {
        let v = intersect(r, clip).map(|x| x * scale);
        let x0 = v[0].floor().max(0.0) as u32;
        let y0 = v[1].floor().max(0.0) as u32;
        let x1 = (v[2].ceil().max(0.0) as u32).min(self.w);
        let y1 = (v[3].ceil().max(0.0) as u32).min(self.h);
        if x1 <= x0 || y1 <= y0 {
            return;
        }
        let (sw, sh) = ((x1 - x0).div_ceil(4), (y1 - y0).div_ceil(4));
        let pass = ((blur * scale) / 4.0 / 3.0).round().max(1.0);
        let sigma = (pass * (pass + 1.0)).sqrt();
        let shape = snap(r, scale);
        let region = [x0 as f32, y0 as f32, x1 as f32, y1 as f32];
        let index = self.frosts;
        self.frosts += 1;
        // The passes' own quads: the quarter-size copy, then a blur each way. Their target
        // size is the small texture's, filled in by `finish`.
        let small = [0.0, 0.0, sw as f32, sh as f32];
        let down = self.insts.len() as u32;
        self.insts.push(Inst { a: small, b: small, d: region, g: [sw as f32, sh as f32, 0.0, 0.0], ..Inst::default() });
        let across = self.insts.len() as u32;
        self.insts.push(Inst { a: small, b: small, f: [0.0, 0.0, sigma, 0.0], g: [sw as f32, sh as f32, 0.0, 0.0], ..Inst::default() });
        self.insts.push(Inst { a: small, b: small, f: [0.0, 1.0, sigma, 0.0], g: [sw as f32, sh as f32, 0.0, 0.0], ..Inst::default() });
        let composite = self.insts.len() as u32;
        self.insts.push(Inst {
            a: region,
            b: region,
            c: [1.0, 1.0, 1.0, 1.0],
            d: [x0 as f32, y0 as f32, sw as f32, sh as f32],
            e: shape,
            f: [FROST, clamp_radius(shape, radius * scale), 0.0, 0.0],
            g: [self.w as f32, self.h as f32, 0.0, 0.0],
        });
        self.ops.push(Op::Frost { region: [x0, y0, x1, y1], index, down, across, composite });
    }

    /// One glyph's ClearType coverage (`rgb`, three bytes a pixel) with its top-left at
    /// (`x`, `y`), in `color`, inside `clip` (device pixels, as `Text::draw` clips).
    #[allow(clippy::too_many_arguments)]
    pub fn glyph(&mut self, key: u64, w: u32, h: u32, rgb: &[u8], x: i32, y: i32, color: Rgba, clip: [f32; 4]) {
        if w == 0 || h == 0 {
            return;
        }
        let bounds = [clip[0].floor().max(0.0), clip[1].floor().max(0.0), clip[2].ceil().min(self.w as f32), clip[3].ceil().min(self.h as f32)];
        let (x0, y0) = (x as f32, y as f32);
        if x0 >= bounds[2] || y0 >= bounds[3] || x0 + w as f32 <= bounds[0] || y0 + h as f32 <= bounds[1] {
            return;
        }
        let Some(at) = self.atlas.place(key, w, h, || rgb.chunks_exact(3).flat_map(|p| [p[0], p[1], p[2], 255]).collect()) else { return };
        let [cr, cg, cb, ca] = color.to_u8();
        self.push(
            Tex::Atlas,
            Inst {
                a: [x0, y0, x0 + w as f32, y0 + h as f32],
                b: bounds,
                c: [cr as f32 / 255.0, cg as f32 / 255.0, cb as f32 / 255.0, ca as f32 / 255.0],
                d: [at[0] as f32, at[1] as f32, at[2] as f32, at[3] as f32],
                f: [GLYPH, 0.0, 0.0, 0.0],
                ..Inst::default()
            },
        );
    }

    /// An icon (premultiplied, its colour already in it) at (`x`, `y`) device pixels, turned
    /// `degrees` about its centre. Clipped as `tree::draw_pixmap` clips: whole or nothing.
    pub fn icon(&mut self, key: u64, pixmap: &Pixmap, x: f32, y: f32, degrees: f32, clip: [f32; 4]) {
        let (px, py) = (x.round(), y.round());
        let (pw, ph) = (pixmap.width() as f32, pixmap.height() as f32);
        if degrees != 0.0 {
            if !(px >= clip[0] && py >= clip[1] && px + pw <= clip[2] && py + ph <= clip[3]) {
                return;
            }
        } else if px + pw <= clip[0] || py + ph <= clip[1] || px >= clip[2] || py >= clip[3] || py < clip[1] || py + ph > clip[3] {
            return;
        }
        let Some(at) = self.atlas.place(key, pixmap.width(), pixmap.height(), || pixmap.data().to_vec()) else { return };
        self.push(
            Tex::Atlas,
            Inst {
                a: [px, py, px + pw, py + ph],
                b: self.whole(),
                c: [1.0, 1.0, 1.0, 1.0],
                d: [at[0] as f32, at[1] as f32, at[2] as f32, at[3] as f32],
                f: [IMAGE, 0.0, 0.0, 0.0],
                g: [0.0, 0.0, degrees.to_radians(), 0.0],
                ..Inst::default()
            },
        );
    }

    /// An image kept between frames (`Kind::Image`), clipped as an icon is.
    pub fn image(&mut self, pixmap: &Rc<Pixmap>, x: f32, y: f32, clip: [f32; 4]) {
        let (px, py) = (x.round(), y.round());
        let (pw, ph) = (pixmap.width() as f32, pixmap.height() as f32);
        if px + pw <= clip[0] || py + ph <= clip[1] || px >= clip[2] || py >= clip[3] || py < clip[1] || py + ph > clip[3] {
            return;
        }
        let key = Rc::as_ptr(pixmap) as usize;
        if !self.images.iter().any(|(k, _)| *k == key) {
            self.images.push((key, pixmap.clone()));
        }
        self.push(Tex::Image(key), Inst { a: [px, py, px + pw, py + ph], b: self.whole(), c: [1.0, 1.0, 1.0, 1.0], d: [0.0, 0.0, pw, ph], f: [IMAGE, 0.0, 0.0, 0.0], ..Inst::default() });
    }

    /// Something only tiny-skia can draw, drawn by it into a pixmap covering `region` (whole
    /// device pixels) and shown inside `bounds`. `draw` gets the pixmap and the region's
    /// top-left, which it subtracts from everything it places.
    pub fn raster(&mut self, region: [f32; 4], bounds: [f32; 4], draw: impl FnOnce(&mut PixmapMut, f32, f32)) {
        let region = [region[0].floor(), region[1].floor(), region[2].ceil(), region[3].ceil()];
        let bounds = intersect(bounds, self.whole());
        let visible = intersect(region, bounds);
        if visible[2] <= visible[0] || visible[3] <= visible[1] {
            return;
        }
        let (w, h) = ((region[2] - region[0]) as u32, (region[3] - region[1]) as u32);
        let Some(mut pixmap) = Pixmap::new(w.max(1), h.max(1)) else { return };
        draw(&mut pixmap.as_mut(), region[0], region[1]);
        let index = self.rasters.len();
        self.rasters.push((pixmap, [region[0], region[1]]));
        self.push(Tex::Raster(index), Inst { a: region, b: bounds, c: [1.0, 1.0, 1.0, 1.0], d: [0.0, 0.0, w as f32, h as f32], f: [IMAGE, 0.0, 0.0, 0.0], ..Inst::default() });
    }

    /// Everything until `pop_layer` drawn into a layer of its own, then laid over what is
    /// under it at `opacity`, within `rect` (device pixels): CSS `opacity` on a box.
    pub fn push_layer(&mut self, rect: [f32; 4], opacity: f32) {
        self.depth += 1;
        self.max_depth = self.max_depth.max(self.depth);
        self.layer_rects.push((rect, opacity));
        self.ops.push(Op::Push);
    }

    pub fn pop_layer(&mut self) {
        let Some((rect, opacity)) = self.layer_rects.pop() else { return };
        let depth = self.depth;
        self.depth -= 1;
        let rect = intersect(rect, self.whole());
        let composite = self.insts.len() as u32;
        self.insts.push(Inst { a: rect, b: rect, c: [1.0, 1.0, 1.0, opacity], d: rect, f: [IMAGE, 0.0, 0.0, 0.0], g: [self.w as f32, self.h as f32, 0.0, 0.0], ..Inst::default() });
        self.ops.push(Op::Pop { composite, depth });
    }
}

/// The pixels `tree::cut` keeps of a rounded shape half out of its clip.
fn cut_bounds(shape: [f32; 4], clip: [f32; 4], scale: f32) -> [f32; 4] {
    let (c, r) = (clip.map(|v| v * scale), shape.map(|v| v * scale));
    [c[0].ceil().max((r[0] - 1.0).floor()).max(0.0), c[1].ceil().max((r[1] - 1.0).floor()).max(0.0), c[2].floor().min((r[2] + 1.0).ceil()), c[3].floor().min((r[3] + 1.0).ceil())]
}

fn clamp_radius(r: [f32; 4], radius: f32) -> f32 {
    radius.min((r[2] - r[0]) / 2.0).min((r[3] - r[1]) / 2.0).max(0.0)
}

fn rgba(c: Rgba) -> [f32; 4] {
    [c.r.clamp(0.0, 1.0), c.g.clamp(0.0, 1.0), c.b.clamp(0.0, 1.0), c.a.clamp(0.0, 1.0)]
}

const SHADER: &str = r#"
struct Inst {
    @location(0) a: vec4<f32>,
    @location(1) b: vec4<f32>,
    @location(2) c: vec4<f32>,
    @location(3) d: vec4<f32>,
    @location(4) e: vec4<f32>,
    @location(5) f: vec4<f32>,
    @location(6) g: vec4<f32>,
}

struct VOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
    @location(1) @interpolate(flat) b: vec4<f32>,
    @location(2) @interpolate(flat) c: vec4<f32>,
    @location(3) @interpolate(flat) d: vec4<f32>,
    @location(4) @interpolate(flat) e: vec4<f32>,
    @location(5) @interpolate(flat) f: vec4<f32>,
    @location(6) @interpolate(flat) g: vec4<f32>,
}

@group(0) @binding(0) var tex: texture_2d<f32>;
@group(0) @binding(1) var samp: sampler;
@group(0) @binding(2) var gamma: texture_2d<f32>;

@vertex
fn vs(@builtin(vertex_index) vi: u32, i: Inst) -> VOut {
    let corner = vec2<f32>(f32(vi & 1u), f32(vi >> 1u));
    var p = mix(i.a.xy, i.a.zw, corner);
    let angle = i.g.z;
    if (angle != 0.0) {
        let centre = (i.a.xy + i.a.zw) * 0.5;
        let q = p - centre;
        let s = sin(angle);
        let k = cos(angle);
        p = centre + vec2<f32>(q.x * k - q.y * s, q.x * s + q.y * k);
    }
    var o: VOut;
    o.pos = vec4<f32>(p.x / i.g.x * 2.0 - 1.0, 1.0 - p.y / i.g.y * 2.0, 0.0, 1.0);
    o.uv = mix(i.d.xy, i.d.zw, corner);
    o.b = i.b;
    o.c = i.c;
    o.d = i.d;
    o.e = i.e;
    o.f = i.f;
    o.g = i.g;
    return o;
}

fn sd_round(p: vec2<f32>, r: vec4<f32>, radius: f32) -> f32 {
    let centre = (r.xy + r.zw) * 0.5;
    let half = (r.zw - r.xy) * 0.5;
    let q = abs(p - centre) - half + vec2<f32>(radius);
    return length(max(q, vec2<f32>(0.0))) + min(max(q.x, q.y), 0.0) - radius;
}

fn cover(p: vec2<f32>, r: vec4<f32>, radius: f32) -> f32 {
    if (r.z <= r.x || r.w <= r.y) {
        return 0.0;
    }
    return clamp(0.5 - sd_round(p, r, radius), 0.0, 1.0);
}

// A Gaussian-blurred rounded box, after Evan Wallace's closed form along x, integrated in y.
fn gauss(x: f32, sigma: f32) -> f32 {
    return exp(-(x * x) / (2.0 * sigma * sigma)) / (2.5066283 * sigma);
}

fn erf2(x: vec2<f32>) -> vec2<f32> {
    let s = sign(x);
    let a = abs(x);
    var r = 1.0 + (0.278393 + (0.230389 + 0.078108 * (a * a)) * a) * a;
    r = r * r;
    return s - s / (r * r);
}

fn shadow_x(x: f32, y: f32, sigma: f32, corner: f32, half: vec2<f32>) -> f32 {
    let delta = min(half.y - corner - abs(y), 0.0);
    let curved = half.x - corner + sqrt(max(0.0, corner * corner - delta * delta));
    let integral = 0.5 + 0.5 * erf2((x + vec2<f32>(-curved, curved)) * (0.70710678 / sigma));
    return integral.y - integral.x;
}

fn shadow(p: vec2<f32>, r: vec4<f32>, corner: f32, sigma: f32) -> f32 {
    let centre = (r.xy + r.zw) * 0.5;
    let half = (r.zw - r.xy) * 0.5;
    let q = p - centre;
    let low = q.y - half.y;
    let high = q.y + half.y;
    let start = clamp(-3.0 * sigma, low, high);
    let end = clamp(3.0 * sigma, low, high);
    let step = (end - start) / 4.0;
    var y = start + step * 0.5;
    var value = 0.0;
    for (var n = 0; n < 4; n++) {
        value += shadow_x(q.x, q.y - y, sigma, corner, half) * gauss(y, sigma) * step;
        y += step;
    }
    return value;
}

struct Shaded {
    color: vec4<f32>,
    mask: vec4<f32>,
}

fn solid(rgb: vec3<f32>, a: f32) -> Shaded {
    return Shaded(vec4<f32>(rgb * a, a), vec4<f32>(a));
}

fn table(value: f32, coverage: f32) -> f32 {
    return textureLoad(gamma, vec2<i32>(i32(round(coverage * 255.0)), i32(round(value * 255.0))), 0).r;
}

fn shade(v: VOut) -> Shaded {
    let p = v.pos.xy;
    if (p.x < v.b.x || p.y < v.b.y || p.x >= v.b.z || p.y >= v.b.w) {
        discard;
    }
    let kind = i32(v.f.x);
    if (kind == 0) {
        return solid(v.c.rgb, v.c.a * cover(p, v.e, v.f.y));
    }
    if (kind == 1) {
        let w = v.f.z;
        let inner = vec4<f32>(v.e.xy + vec2<f32>(w), v.e.zw - vec2<f32>(w));
        let ring = max(cover(p, v.e, v.f.y) - cover(p, inner, min(v.f.w, min(inner.z - inner.x, inner.w - inner.y) * 0.5)), 0.0);
        return solid(v.c.rgb, v.c.a * ring);
    }
    if (kind == 2) {
        return solid(v.c.rgb, v.c.a * clamp(shadow(p, v.e, v.f.y, v.f.z), 0.0, 1.0));
    }
    if (kind == 3) {
        // ClearType: each channel's coverage corrected for this text colour (`text::Blend`),
        // then scaled by the colour's own alpha.
        let coverage = textureLoad(tex, vec2<i32>(floor(v.uv)), 0).rgb;
        let c = vec3<f32>(table(v.c.r, coverage.r), table(v.c.g, coverage.g), table(v.c.b, coverage.b)) * v.c.a;
        return Shaded(vec4<f32>(v.c.rgb * c, 1.0), vec4<f32>(c, 1.0));
    }
    if (kind == 4) {
        let t = textureSampleLevel(tex, samp, v.uv / vec2<f32>(textureDimensions(tex)), 0.0) * v.c.a;
        return Shaded(t, vec4<f32>(t.a));
    }
    // Frost: the blurred quarter-size copy, scaled back up, inside the rounded shape.
    let s = (p - v.d.xy) / 4.0;
    let t = textureSampleLevel(tex, samp, s / v.d.zw, 0.0);
    let a = cover(p, v.e, v.f.y);
    return Shaded(vec4<f32>(t.rgb * a, a), vec4<f32>(a));
}

// The quarter-size copy: each small pixel the average of the block of the target it stands for.
@fragment
fn fs_down(v: VOut) -> @location(0) vec4<f32> {
    let s = vec2<u32>(floor(v.pos.xy));
    let x0 = u32(v.d.x) + s.x * 4u;
    let y0 = u32(v.d.y) + s.y * 4u;
    let x1 = min(x0 + 4u, u32(v.d.z));
    let y1 = min(y0 + 4u, u32(v.d.w));
    var sum = vec4<f32>(0.0);
    var n = 0.0;
    for (var y = y0; y < y1; y++) {
        for (var x = x0; x < x1; x++) {
            sum += textureLoad(tex, vec2<u32>(x, y), 0);
            n += 1.0;
        }
    }
    return sum / max(n, 1.0);
}

// One way of a separable Gaussian, edges held.
@fragment
fn fs_blur(v: VOut) -> @location(0) vec4<f32> {
    let size = vec2<i32>(textureDimensions(tex));
    let at = vec2<i32>(floor(v.pos.xy));
    let sigma = max(v.f.z, 0.5);
    let reach = min(i32(ceil(sigma * 3.0)), 32);
    let step = select(vec2<i32>(1, 0), vec2<i32>(0, 1), v.f.y > 0.5);
    var sum = vec4<f32>(0.0);
    var total = 0.0;
    for (var i = -reach; i <= reach; i++) {
        let w = exp(-f32(i * i) / (2.0 * sigma * sigma));
        let q = clamp(at + step * i, vec2<i32>(0), size - vec2<i32>(1));
        sum += textureLoad(tex, q, 0) * w;
        total += w;
    }
    return sum / total;
}

// The finished frame onto the window.
@fragment
fn fs_blit(v: VOut) -> @location(0) vec4<f32> {
    return vec4<f32>(textureLoad(tex, vec2<i32>(floor(v.pos.xy)), 0).rgb, 1.0);
}
"#;

const DUAL: &str = r#"
struct Out {
    @location(0) @blend_src(0) color: vec4<f32>,
    @location(0) @blend_src(1) mask: vec4<f32>,
}

@fragment
fn fs(v: VOut) -> Out {
    let s = shade(v);
    return Out(s.color, s.mask);
}
"#;

const SINGLE: &str = r#"
@fragment
fn fs(v: VOut) -> @location(0) vec4<f32> {
    let s = shade(v);
    if (i32(v.f.x) == 3) {
        let m = (s.mask.r + s.mask.g + s.mask.b) / 3.0;
        return vec4<f32>(v.c.rgb * m, m);
    }
    return s.color;
}
"#;

/// A texture with its view and the bind group that samples it.
struct Bound {
    texture: wgpu::Texture,
    view: wgpu::TextureView,
    group: wgpu::BindGroup,
    w: u32,
    h: u32,
}

pub struct Gpu {
    // The surface goes before the window it draws into.
    surface: Option<(wgpu::Surface<'static>, wgpu::SurfaceConfiguration)>,
    _window: Option<Rc<Window>>,
    adapter: wgpu::Adapter,
    device: wgpu::Device,
    queue: wgpu::Queue,
    main: wgpu::RenderPipeline,
    down: wgpu::RenderPipeline,
    blur: wgpu::RenderPipeline,
    blit: Option<wgpu::RenderPipeline>,
    layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
    gamma: wgpu::TextureView,
    atlas: Bound,
    instances: wgpu::Buffer,
    frame: Option<Bound>,
    layers: Vec<Bound>,
    smalls: Vec<(Bound, Bound)>,
    rasters: Vec<Bound>,
    images: HashMap<usize, (Rc<Pixmap>, Bound, u64)>,
    count: u64,
    pub scene: Scene,
    background: [f64; 4],
    /// What the adapter is, for Settings.
    pub name: String,
}

/// Waits for one of wgpu's futures; on a native backend they are ready when first asked.
fn block<F: Future>(future: F) -> F::Output {
    let mut future = std::pin::pin!(future);
    let mut context = std::task::Context::from_waker(std::task::Waker::noop());
    loop {
        if let std::task::Poll::Ready(value) = future.as_mut().poll(&mut context) {
            return value;
        }
        std::thread::yield_now();
    }
}

const FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8Unorm;

impl Gpu {
    /// A renderer drawing into `window`, or why there cannot be one.
    pub fn for_window(window: Rc<Window>, gamma: &[u8]) -> Result<Gpu, String> {
        let instance = Gpu::instance();
        // SAFETY: the window is kept alive in `_window` for as long as the surface, which is
        // declared before it and so dropped first.
        let surface = unsafe {
            // wgpu 30 wants the display a window belongs to as well as the window itself.
            let target = wgpu::SurfaceTargetUnsafe::from_display_and_window(&*window, &*window).map_err(|e| e.to_string())?;
            instance.create_surface_unsafe(target).map_err(|e| e.to_string())?
        };
        let mut gpu = Gpu::build(&instance, Some(&surface), gamma)?;
        let size = window.inner_size();
        let config = gpu.surface_config(&surface, size.width.max(1), size.height.max(1))?;
        surface.configure(&gpu.device, &config);
        gpu.blit = Some(gpu.pipeline(config.format, "fs_blit", None));
        gpu.surface = Some((surface, config));
        gpu._window = Some(window);
        Ok(gpu)
    }

    /// A renderer with no window, for shots and the bench: `finish` leaves the frame to `read`.
    pub fn offscreen(gamma: &[u8]) -> Result<Gpu, String> {
        Gpu::build(&Gpu::instance(), None, gamma)
    }

    fn instance() -> wgpu::Instance {
        let mut desc = wgpu::InstanceDescriptor::new_without_display_handle();
        desc.backends = if cfg!(windows) { wgpu::Backends::DX12 } else { wgpu::Backends::METAL };
        wgpu::Instance::new(desc)
    }

    fn build(instance: &wgpu::Instance, surface: Option<&wgpu::Surface>, gamma: &[u8]) -> Result<Gpu, String> {
        let adapter = block(instance.request_adapter(&wgpu::RequestAdapterOptions {
            // A file browser does not need the discrete card woken up on a laptop.
            power_preference: wgpu::PowerPreference::LowPower,
            force_fallback_adapter: false,
            compatible_surface: surface,
            apply_limit_buckets: false,
        }))
        .map_err(|e| format!("no graphics adapter ({e})"))?;
        let info = adapter.get_info();
        // A software adapter (WARP) would be slower than drawing on the CPU ourselves.
        if info.device_type == wgpu::DeviceType::Cpu {
            return Err(format!("only a software adapter ({})", info.name));
        }
        let dual = adapter.features().contains(wgpu::Features::DUAL_SOURCE_BLENDING);
        let (device, queue) = block(adapter.request_device(&wgpu::DeviceDescriptor {
            label: Some("umakbang"),
            required_features: if dual { wgpu::Features::DUAL_SOURCE_BLENDING } else { wgpu::Features::empty() },
            required_limits: wgpu::Limits::default().using_resolution(adapter.limits()),
            // Smaller allocations: memory is what this costs, and the frames are small.
            memory_hints: wgpu::MemoryHints::MemoryUsage,
            ..Default::default()
        }))
        .map_err(|e| format!("the graphics device would not start ({e})"))?;
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: None,
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture { sample_type: wgpu::TextureSampleType::Float { filterable: true }, view_dimension: wgpu::TextureViewDimension::D2, multisampled: false },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry { binding: 1, visibility: wgpu::ShaderStages::FRAGMENT, ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering), count: None },
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture { sample_type: wgpu::TextureSampleType::Float { filterable: true }, view_dimension: wgpu::TextureViewDimension::D2, multisampled: false },
                    count: None,
                },
            ],
        });
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            ..Default::default()
        });
        let gamma_texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("gamma"),
            size: wgpu::Extent3d { width: 256, height: 256, depth_or_array_layers: 1 },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::R8Unorm,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        queue.write_texture(
            wgpu::TexelCopyTextureInfo { texture: &gamma_texture, mip_level: 0, origin: wgpu::Origin3d::ZERO, aspect: wgpu::TextureAspect::All },
            gamma,
            wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(256), rows_per_image: Some(256) },
            wgpu::Extent3d { width: 256, height: 256, depth_or_array_layers: 1 },
        );
        let gamma = gamma_texture.create_view(&wgpu::TextureViewDescriptor::default());
        let source = format!("{}{SHADER}{}", if dual { "enable dual_source_blending;\n" } else { "" }, if dual { DUAL } else { SINGLE });
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor { label: Some("ui"), source: wgpu::ShaderSource::Wgsl(source.into()) });
        let instances = device.create_buffer(&wgpu::BufferDescriptor { label: Some("instances"), size: 1 << 20, usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST, mapped_at_creation: false });
        let scene = Scene::new();
        let gpu = Gpu {
            surface: None,
            _window: None,
            main: Gpu::make_pipeline(&device, &module, &layout, FORMAT, "fs", Some(Gpu::blend(dual))),
            down: Gpu::make_pipeline(&device, &module, &layout, FORMAT, "fs_down", None),
            blur: Gpu::make_pipeline(&device, &module, &layout, FORMAT, "fs_blur", None),
            blit: None,
            atlas: Gpu::bound_raw(&device, &layout, &sampler, &gamma, scene.atlas.size, scene.atlas.size, "atlas", wgpu::TextureUsages::empty()),
            layout,
            sampler,
            gamma,
            instances,
            frame: None,
            layers: Vec::new(),
            smalls: Vec::new(),
            rasters: Vec::new(),
            images: HashMap::new(),
            count: 0,
            scene,
            background: [0.0, 0.0, 0.0, 1.0],
            name: format!("{} ({:?})", info.name, info.backend),
            adapter,
            device,
            queue,
        };
        Ok(gpu)
    }

    fn blend(dual: bool) -> wgpu::BlendState {
        if dual {
            let c = wgpu::BlendComponent { src_factor: wgpu::BlendFactor::One, dst_factor: wgpu::BlendFactor::OneMinusSrc1, operation: wgpu::BlendOperation::Add };
            wgpu::BlendState { color: c, alpha: c }
        } else {
            wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING
        }
    }

    fn make_pipeline(device: &wgpu::Device, module: &wgpu::ShaderModule, layout: &wgpu::BindGroupLayout, format: wgpu::TextureFormat, entry: &str, blend: Option<wgpu::BlendState>) -> wgpu::RenderPipeline {
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor { label: None, bind_group_layouts: &[Some(layout)], immediate_size: 0 });
        let attributes = wgpu::vertex_attr_array![0 => Float32x4, 1 => Float32x4, 2 => Float32x4, 3 => Float32x4, 4 => Float32x4, 5 => Float32x4, 6 => Float32x4];
        device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some(entry),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module,
                entry_point: Some("vs"),
                compilation_options: Default::default(),
                buffers: &[Some(wgpu::VertexBufferLayout { array_stride: std::mem::size_of::<Inst>() as u64, step_mode: wgpu::VertexStepMode::Instance, attributes: &attributes })],
            },
            primitive: wgpu::PrimitiveState { topology: wgpu::PrimitiveTopology::TriangleStrip, ..Default::default() },
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            fragment: Some(wgpu::FragmentState { module, entry_point: Some(entry), compilation_options: Default::default(), targets: &[Some(wgpu::ColorTargetState { format, blend, write_mask: wgpu::ColorWrites::ALL })] }),
            multiview_mask: None,
            cache: None,
        })
    }

    fn pipeline(&self, format: wgpu::TextureFormat, entry: &str, blend: Option<wgpu::BlendState>) -> wgpu::RenderPipeline {
        let source = format!("{SHADER}{SINGLE}");
        let module = self.device.create_shader_module(wgpu::ShaderModuleDescriptor { label: Some("blit"), source: wgpu::ShaderSource::Wgsl(source.into()) });
        Gpu::make_pipeline(&self.device, &module, &self.layout, format, entry, blend)
    }

    fn surface_config(&self, surface: &wgpu::Surface, w: u32, h: u32) -> Result<wgpu::SurfaceConfiguration, String> {
        let adapter_caps = surface.get_capabilities(&self.adapter);
        let format = adapter_caps
            .formats
            .iter()
            .copied()
            .find(|f| matches!(f, wgpu::TextureFormat::Bgra8Unorm | wgpu::TextureFormat::Rgba8Unorm))
            .ok_or("the window cannot take an 8-bit frame")?;
        Ok(wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format,
            color_space: Default::default(),
            width: w,
            height: h,
            present_mode: wgpu::PresentMode::Fifo,
            desired_maximum_frame_latency: 1,
            alpha_mode: if adapter_caps.alpha_modes.contains(&wgpu::CompositeAlphaMode::Opaque) { wgpu::CompositeAlphaMode::Opaque } else { adapter_caps.alpha_modes[0] },
            view_formats: vec![],
        })
    }

    fn bound_raw(device: &wgpu::Device, layout: &wgpu::BindGroupLayout, sampler: &wgpu::Sampler, gamma: &wgpu::TextureView, w: u32, h: u32, label: &str, extra: wgpu::TextureUsages) -> Bound {
        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some(label),
            size: wgpu::Extent3d { width: w.max(1), height: h.max(1), depth_or_array_layers: 1 },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: FORMAT,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST | extra,
            view_formats: &[],
        });
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        let group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: None,
            layout,
            entries: &[
                wgpu::BindGroupEntry { binding: 0, resource: wgpu::BindingResource::TextureView(&view) },
                wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::Sampler(sampler) },
                wgpu::BindGroupEntry { binding: 2, resource: wgpu::BindingResource::TextureView(gamma) },
            ],
        });
        Bound { texture, view, group, w: w.max(1), h: h.max(1) }
    }

    fn bound(&self, w: u32, h: u32, label: &str, target: bool) -> Bound {
        let extra = if target { wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC } else { wgpu::TextureUsages::empty() };
        Gpu::bound_raw(&self.device, &self.layout, &self.sampler, &self.gamma, w, h, label, extra)
    }

    /// Starts a frame `w` x `h` over `background`; record into the returned scene, then `finish`.
    pub fn begin(&mut self, w: u32, h: u32, background: Rgba) -> &mut Scene {
        self.background = [background.r as f64, background.g as f64, background.b as f64, 1.0];
        if let Some((surface, config)) = self.surface.as_mut() {
            if config.width != w || config.height != h {
                config.width = w;
                config.height = h;
                surface.configure(&self.device, config);
            }
        }
        if !self.frame.as_ref().is_some_and(|f| f.w == w && f.h == h) {
            self.frame = Some(self.bound(w, h, "frame", true));
            self.layers.clear();
        }
        self.scene.reset(w, h);
        &mut self.scene
    }

    /// Draws the recorded scene, and shows it when there is a window. True when the atlas
    /// filled up and the frame is missing something: draw another.
    pub fn finish(&mut self) -> bool {
        self.count += 1;
        let (w, h) = (self.scene.w, self.scene.h);
        // Glyphs and icons first seen this frame.
        for (at, pixels) in self.scene.atlas.pending.drain(..) {
            self.queue.write_texture(
                wgpu::TexelCopyTextureInfo { texture: &self.atlas.texture, mip_level: 0, origin: wgpu::Origin3d { x: at[0], y: at[1], z: 0 }, aspect: wgpu::TextureAspect::All },
                &pixels,
                wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some((at[2] - at[0]) * 4), rows_per_image: None },
                wgpu::Extent3d { width: at[2] - at[0], height: at[3] - at[1], depth_or_array_layers: 1 },
            );
        }
        // This frame's rasters, into textures kept while their sizes hold.
        for (i, (pixmap, _)) in self.scene.rasters.iter().enumerate() {
            let (pw, ph) = (pixmap.width(), pixmap.height());
            if self.rasters.get(i).is_none_or(|b| b.w != pw || b.h != ph) {
                let bound = self.bound(pw, ph, "raster", false);
                if i < self.rasters.len() {
                    self.rasters[i] = bound;
                } else {
                    self.rasters.push(bound);
                }
            }
            self.write(&self.rasters[i].texture, pixmap);
        }
        // Images, uploaded once and let go when a frame passes without them.
        for (key, pixmap) in std::mem::take(&mut self.scene.images) {
            match self.images.get_mut(&key) {
                Some(entry) => entry.2 = self.count,
                None => {
                    let bound = self.bound(pixmap.width(), pixmap.height(), "image", false);
                    self.write(&bound.texture, &pixmap);
                    self.images.insert(key, (pixmap, bound, self.count));
                }
            }
        }
        let count = self.count;
        self.images.retain(|_, entry| entry.2 + 120 > count);
        // Layers and the frost passes' small textures.
        while self.layers.len() < self.scene.max_depth {
            self.layers.push(self.bound(w, h, "layer", true));
        }
        for op in &self.scene.ops {
            if let Op::Frost { region, index, .. } = op {
                let (sw, sh) = ((region[2] - region[0]).div_ceil(4), (region[3] - region[1]).div_ceil(4));
                if self.smalls.get(*index).is_none_or(|(a, _)| a.w != sw || a.h != sh) {
                    let pair = (self.bound(sw, sh, "frost a", true), self.bound(sw, sh, "frost b", true));
                    if *index < self.smalls.len() {
                        self.smalls[*index] = pair;
                    } else {
                        self.smalls.push(pair);
                    }
                }
            }
        }
        // Every quad at once.
        let bytes = unsafe { std::slice::from_raw_parts(self.scene.insts.as_ptr() as *const u8, std::mem::size_of_val(self.scene.insts.as_slice())) };
        if bytes.len() as u64 > self.instances.size() {
            self.instances = self.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("instances"),
                size: (bytes.len() as u64).next_power_of_two(),
                usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
        }
        if !bytes.is_empty() {
            self.queue.write_buffer(&self.instances, 0, bytes);
        }

        let mut encoder = self.device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("frame") });
        {
            let frame = self.frame.as_ref().expect("begun");
            // The stack of targets: the frame, then any layers, each cleared the first time.
            let mut stack: Vec<(&Bound, bool)> = vec![(frame, false)];
            let mut pass: Option<wgpu::RenderPass> = None;
            let background = self.background;
            let open = |encoder: &mut wgpu::CommandEncoder, stack: &mut Vec<(&Bound, bool)>| -> wgpu::RenderPass<'static> {
                let depth = stack.len();
                let (target, used) = stack.last_mut().expect("frame");
                let load = if *used {
                    wgpu::LoadOp::Load
                } else if depth == 1 {
                    wgpu::LoadOp::Clear(wgpu::Color { r: background[0], g: background[1], b: background[2], a: 1.0 })
                } else {
                    wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT)
                };
                *used = true;
                encoder
                    .begin_render_pass(&wgpu::RenderPassDescriptor {
                        label: None,
                        color_attachments: &[Some(wgpu::RenderPassColorAttachment { view: &target.view, depth_slice: None, resolve_target: None, ops: wgpu::Operations { load, store: wgpu::StoreOp::Store } })],
                        ..Default::default()
                    })
                    .forget_lifetime()
            };
            for op in &self.scene.ops {
                match op {
                    Op::Draw { tex, start, count } => {
                        let group = match tex {
                            Tex::Atlas => &self.atlas.group,
                            Tex::Image(key) => match self.images.get(key) {
                                Some(entry) => &entry.1.group,
                                None => continue,
                            },
                            Tex::Raster(i) => &self.rasters[*i].group,
                        };
                        let p = pass.get_or_insert_with(|| open(&mut encoder, &mut stack));
                        p.set_pipeline(&self.main);
                        p.set_vertex_buffer(0, self.instances.slice(..));
                        p.set_bind_group(0, group, &[]);
                        p.draw(0..4, *start..*start + *count);
                    }
                    Op::Frost { index, down, across, composite, .. } => {
                        pass = None;
                        let source = stack.last().expect("frame").0;
                        let (a, b) = &self.smalls[*index];
                        for (target, pipeline, group, inst) in [(a, &self.down, &source.group, *down), (b, &self.blur, &a.group, *across), (a, &self.blur, &b.group, *across + 1)] {
                            let mut p = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                                label: None,
                                color_attachments: &[Some(wgpu::RenderPassColorAttachment { view: &target.view, depth_slice: None, resolve_target: None, ops: wgpu::Operations { load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT), store: wgpu::StoreOp::Store } })],
                                ..Default::default()
                            });
                            p.set_pipeline(pipeline);
                            p.set_vertex_buffer(0, self.instances.slice(..));
                            p.set_bind_group(0, group, &[]);
                            p.draw(0..4, inst..inst + 1);
                        }
                        let p = pass.get_or_insert_with(|| open(&mut encoder, &mut stack));
                        p.set_pipeline(&self.main);
                        p.set_vertex_buffer(0, self.instances.slice(..));
                        p.set_bind_group(0, &a.group, &[]);
                        p.draw(0..4, *composite..*composite + 1);
                    }
                    Op::Push => {
                        pass = None;
                        let depth = stack.len();
                        stack.push((&self.layers[depth - 1], false));
                    }
                    Op::Pop { composite, depth } => {
                        pass = None;
                        if stack.len() > 1 {
                            stack.pop();
                        }
                        let layer = &self.layers[*depth - 1];
                        let p = pass.get_or_insert_with(|| open(&mut encoder, &mut stack));
                        p.set_pipeline(&self.main);
                        p.set_vertex_buffer(0, self.instances.slice(..));
                        p.set_bind_group(0, &layer.group, &[]);
                        p.draw(0..4, *composite..*composite + 1);
                    }
                }
            }
            // A frame with nothing in it is still cleared to the background.
            if !stack[0].1 {
                pass.get_or_insert_with(|| open(&mut encoder, &mut stack));
            }
        }

        let mut shown = None;
        if let (Some((surface, config)), Some(blit)) = (self.surface.as_ref(), self.blit.as_ref()) {
            let texture = match surface.get_current_texture() {
                wgpu::CurrentSurfaceTexture::Success(t) | wgpu::CurrentSurfaceTexture::Suboptimal(t) => Some(t),
                wgpu::CurrentSurfaceTexture::Outdated | wgpu::CurrentSurfaceTexture::Lost => {
                    surface.configure(&self.device, config);
                    None
                }
                _ => None,
            };
            if let Some(texture) = texture {
                let view = texture.texture.create_view(&wgpu::TextureViewDescriptor::default());
                // The blit's quad covers the window: one instance, written after the scene's.
                let quad = Inst { a: [0.0, 0.0, w as f32, h as f32], b: [0.0, 0.0, w as f32, h as f32], g: [w as f32, h as f32, 0.0, 0.0], ..Inst::default() };
                let at = self.scene.insts.len() as u64 * std::mem::size_of::<Inst>() as u64;
                if at + std::mem::size_of::<Inst>() as u64 <= self.instances.size() {
                    let bytes = unsafe { std::slice::from_raw_parts(&quad as *const Inst as *const u8, std::mem::size_of::<Inst>()) };
                    self.queue.write_buffer(&self.instances, at, bytes);
                    let mut p = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                        label: None,
                        color_attachments: &[Some(wgpu::RenderPassColorAttachment { view: &view, depth_slice: None, resolve_target: None, ops: wgpu::Operations { load: wgpu::LoadOp::Clear(wgpu::Color::BLACK), store: wgpu::StoreOp::Store } })],
                        ..Default::default()
                    });
                    p.set_pipeline(blit);
                    p.set_vertex_buffer(0, self.instances.slice(..));
                    p.set_bind_group(0, &self.frame.as_ref().expect("begun").group, &[]);
                    let i = self.scene.insts.len() as u32;
                    p.draw(0..4, i..i + 1);
                } else {
                    // No room for the blit's quad this frame: grow next time.
                    self.instances = self.device.create_buffer(&wgpu::BufferDescriptor {
                        label: Some("instances"),
                        size: (at * 2).next_power_of_two(),
                        usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
                        mapped_at_creation: false,
                    });
                }
                shown = Some(texture);
            }
        }
        self.queue.submit([encoder.finish()]);
        if let Some(texture) = shown {
            self.queue.present(texture);
        }
        self.scene.atlas.full
    }

    fn write(&self, texture: &wgpu::Texture, pixmap: &Pixmap) {
        self.queue.write_texture(
            wgpu::TexelCopyTextureInfo { texture, mip_level: 0, origin: wgpu::Origin3d::ZERO, aspect: wgpu::TextureAspect::All },
            pixmap.data(),
            wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(pixmap.width() * 4), rows_per_image: None },
            wgpu::Extent3d { width: pixmap.width(), height: pixmap.height(), depth_or_array_layers: 1 },
        );
    }

    /// Waits for the last frame to finish on the card: what the bench times.
    pub fn wait(&self) {
        let _ = self.device.poll(wgpu::PollType::wait_indefinitely());
    }

    /// The last frame, read back: for shots, to compare with the CPU renderer's.
    pub fn read(&self) -> Option<Pixmap> {
        let frame = self.frame.as_ref()?;
        let row = (frame.w * 4).div_ceil(256) * 256;
        let buffer = self.device.create_buffer(&wgpu::BufferDescriptor { label: Some("read"), size: (row * frame.h) as u64, usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ, mapped_at_creation: false });
        let mut encoder = self.device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("read") });
        encoder.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo { texture: &frame.texture, mip_level: 0, origin: wgpu::Origin3d::ZERO, aspect: wgpu::TextureAspect::All },
            wgpu::TexelCopyBufferInfo { buffer: &buffer, layout: wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(row), rows_per_image: None } },
            wgpu::Extent3d { width: frame.w, height: frame.h, depth_or_array_layers: 1 },
        );
        self.queue.submit([encoder.finish()]);
        let slice = buffer.slice(..);
        slice.map_async(wgpu::MapMode::Read, |_| {});
        self.wait();
        let data = slice.get_mapped_range().ok()?;
        let mut pixmap = Pixmap::new(frame.w, frame.h)?;
        for y in 0..frame.h as usize {
            let from = &data[y * row as usize..y * row as usize + frame.w as usize * 4];
            pixmap.data_mut()[y * frame.w as usize * 4..(y + 1) * frame.w as usize * 4].copy_from_slice(from);
        }
        Some(pixmap)
    }
}
