//! A take's shots as a slide: each record a state per shot, one node per record slot.
//!
//! ```text
//!  shot (frames [first, first + repeat)) ──► for each record, in draw order:
//!     shape key1 (+ grows) ──M1──► scene points (+ M2·shape key2 for a morph)
//!     reveal window [lo, hi] ──► curves cut by de Casteljau
//!     paint (+ paint 2 by mix) ──► fill / stroke / background rows, mixed in OKLab
//!     or: textured quad (a picture) ──M1──► texture placed by an affine map, opacity
//!  ──► keyframe of node = slot at t = first / fps
//! ```
//!
//! Consecutive states of a slot blend linearly when their shape is the same (a move, a fade),
//! and step otherwise. Records that are neither paths nor pictures (surfaces, points) are
//! left out.

use super::read::{self, RECORD, Shape, Shot, Take};
use crate::manimslide::ops;
use crate::manimslide::timeline::{
    Cap, Ease, Frame, ImageState, Join, Keyframe, NodeState, PathState, Seen, Slide, Subpath,
    Texture,
};
use anyhow::bail;
use std::collections::HashMap;
use std::sync::OnceLock;

// Record layout: 8 u64 keys, then 68 f32 (ManimGX `render::Record`).
const KEY1: usize = 0;
const KEY2: usize = 1;
const FILL_ROWS: usize = 2;
const STROKE_ROWS: usize = 3;
const FILL_ROWS2: usize = 4;
const STROKE_ROWS2: usize = 5;
const TEXTURE_KEY: usize = 6;
const FLAGS: usize = 7;
/// Float offsets, counted from the first float (byte 64).
const M1: usize = 0;
const M2: usize = 12;
const FILL: usize = 24;
const STROKE: usize = 28;
const BACKGROUND: usize = 32;
const FILL2: usize = 36;
const STROKE2: usize = 40;
const BACKGROUND2: usize = 44;
const PARAMS: usize = 48;
const GRADIENT_A: usize = 52;
const GRADIENT_B: usize = 56;
const DASH: usize = 60;
const FLOATS_AT: usize = 64;

const FLAG_OVERLAY: u64 = 1;
/// A cue, for the lecturer only: set by Rnote's driver (`record_takes.py`), not by ManimGX.
const FLAG_CUE: u64 = 1 << 32;
const CAP_SHIFT: u64 = 6;
const JOINT_SHIFT: u64 = 8;
const TWO_BITS: u64 = 3;

// View layout (f32).
const VIEW_PROJECTION: usize = 0;
const VIEW_WIDTH: usize = 32;
const VIEW_HEIGHT: usize = 33;
const VIEW_THREE_D: usize = 39;
const VIEW_BACKGROUND: usize = 44;
const VIEW_MIN_LEN: usize = 48;

/// Section types (ManimGX `next_section`).
const SECTION_SKIP: &str = "presentation.skip";
const SECTION_LOOPS: [&str; 2] = ["presentation.loop", "presentation.complete_loop"];
/// The slide type when the last section goes on by itself (slide-format.md 9).
const TYPE_SKIP: &str = "presentation.skip";
const TYPE_NORMAL: &str = "default.normal";

/// Numbers per point in a take (x, y, z) and in a slide (x, y).
const TAKE_DIMS: usize = 3;

struct Record<'a> {
    bytes: &'a [u8],
}

impl Record<'_> {
    fn key(&self, i: usize) -> u64 {
        u64::from_le_bytes(self.bytes[8 * i..8 * i + 8].try_into().unwrap())
    }

    fn f(&self, i: usize) -> f64 {
        let at = FLOATS_AT + 4 * i;
        f32::from_le_bytes(self.bytes[at..at + 4].try_into().unwrap()) as f64
    }

    fn rgba(&self, i: usize) -> [f64; 4] {
        std::array::from_fn(|k| self.f(i + k))
    }

    fn matrix(&self, i: usize) -> [f64; 12] {
        std::array::from_fn(|k| self.f(i + k))
    }

    fn overlay(&self) -> bool {
        self.key(FLAGS) & FLAG_OVERLAY != 0
    }

    fn seen(&self) -> Seen {
        if self.key(FLAGS) & FLAG_CUE != 0 {
            return Seen::ByLecturer;
        }
        Seen::ByAll
    }
}

/// The camera of a 2D view: frame size and center in scene units.
fn frame_of(shot: &Shot) -> anyhow::Result<Frame> {
    let v = &shot.view;
    if v.len() < VIEW_MIN_LEN {
        bail!("view too short");
    }
    if v[VIEW_THREE_D] > 0.5 {
        bail!("3D scenes cannot be shown as 2D slides");
    }

    // Projection, column-major: clip_x = (x - cx) / hw, so P00 = 1/hw and P03 = -cx/hw.
    let p = |r: usize, c: usize| v[VIEW_PROJECTION + c * 4 + r] as f64;
    let (hw, hh) = (1.0 / p(0, 0), 1.0 / p(1, 1));
    Ok(Frame {
        pw: v[VIEW_WIDTH] as f64,
        ph: v[VIEW_HEIGHT] as f64,
        fw: 2.0 * hw,
        fh: 2.0 * hh,
        cx: -p(0, 3) * hw,
        cy: -p(1, 3) * hh,
    })
}

/// Camera frames this close, as a share of the frame width, are the same camera.
const CAMERA_TOLERANCE: f64 = 1e-6;

/// Whether two shots look through the same camera: no zoom, no pan between them.
fn same_camera(a: &Frame, b: &Frame) -> bool {
    let tolerance = CAMERA_TOLERANCE * a.fw.abs();

    [(a.fw, b.fw), (a.fh, b.fh), (a.cx, b.cx), (a.cy, b.cy)]
        .iter()
        .all(|(a, b)| (a - b).abs() <= tolerance)
}

fn background_of(shot: &Shot) -> (String, f64) {
    let c = |i: usize| (shot.view[VIEW_BACKGROUND + i].clamp(0.0, 1.0) * 255.0).round() as u8;
    (
        format!("#{:02X}{:02X}{:02X}", c(0), c(1), c(2)),
        shot.view[VIEW_BACKGROUND + 3] as f64,
    )
}

// -- color: ManimGX mixes in OKLab, weighted by opacity (render.rs mix_rgba) ---------

fn to_linear(c: f64) -> f64 {
    if c <= 0.04045 {
        c / 12.92
    } else {
        ((c + 0.055) / 1.055).powf(2.4)
    }
}

fn to_srgb(c: f64) -> f64 {
    let c = c.clamp(0.0, 1.0);
    if c <= 0.0031308 {
        12.92 * c
    } else {
        1.055 * c.powf(1.0 / 2.4) - 0.055
    }
}

fn oklab(rgb: [f64; 3]) -> [f64; 3] {
    let [r, g, b] = rgb.map(to_linear);
    let l = (0.4122214708 * r + 0.5363325363 * g + 0.0514459929 * b).cbrt();
    let m = (0.2119034982 * r + 0.6806995451 * g + 0.1073969566 * b).cbrt();
    let s = (0.0883024619 * r + 0.2817188376 * g + 0.6299787005 * b).cbrt();
    [
        0.2104542553 * l + 0.7936177850 * m - 0.0040720468 * s,
        1.9779984951 * l - 2.4285922050 * m + 0.4505937099 * s,
        0.0259040371 * l + 0.7827717662 * m - 0.8086757660 * s,
    ]
}

fn from_oklab([lab_l, a, b]: [f64; 3]) -> [f64; 3] {
    let l = (lab_l + 0.3963377774 * a + 0.2158037573 * b).powi(3);
    let m = (lab_l - 0.1055613458 * a - 0.0638541728 * b).powi(3);
    let s = (lab_l - 0.0894841775 * a - 1.2914855480 * b).powi(3);
    [
        4.0767416621 * l - 3.3077115913 * m + 0.2309699292 * s,
        -1.2684380046 * l + 2.6097574011 * m - 0.3413193965 * s,
        -0.0041960863 * l - 0.7034186147 * m + 1.7076147010 * s,
    ]
    .map(to_srgb)
}

/// ManimGX's paint mix: OKLab weighted by each side's opacity.
fn mix_rgba(a: [f64; 4], b: [f64; 4], t: f64) -> [f64; 4] {
    if t <= 0.0 || a == b {
        return a;
    }
    if t >= 1.0 {
        return b;
    }
    let (wa, wb) = (a[3] * (1.0 - t), b[3] * t);
    let opacity = wa + wb;
    if a[..3] == b[..3] {
        return [a[0], a[1], a[2], opacity];
    }

    let (la, lb) = (oklab([a[0], a[1], a[2]]), oklab([b[0], b[1], b[2]]));
    let lab: [f64; 3] = if opacity > 1e-9 {
        std::array::from_fn(|i| (la[i] * wa + lb[i] * wb) / opacity)
    } else {
        std::array::from_fn(|i| la[i] + (lb[i] - la[i]) * t)
    };
    let [r, g, bl] = from_oklab(lab);
    [r, g, bl, opacity]
}

/// Flat RGBA rows of one paint: the brush's rows (mixed with paint 2's) or its one color.
fn paint_rows(
    take: &Take,
    rec: &Record,
    color: usize,
    color2: usize,
    rows: usize,
    rows2: usize,
) -> Vec<f64> {
    let mix = rec.f(DASH + 3);
    let brush = take.rows.get(&rec.key(rows)).filter(|r| r.len() > 1);
    let Some(brush) = brush else {
        return mix_rgba(rec.rgba(color), rec.rgba(color2), mix).to_vec();
    };

    let brush2 = take
        .rows
        .get(&rec.key(rows2))
        .filter(|r| r.len() == brush.len())
        .unwrap_or(brush);
    brush
        .iter()
        .zip(brush2.iter())
        .flat_map(|(a, b)| mix_rgba(a.map(f64::from), b.map(f64::from), mix))
        .collect()
}

// -- geometry ------------------------------------------------------------------------

/// The shape's control points with the curves grown by frame `frame`, and its subpaths.
fn grown(shape: &Shape, frame: u64) -> (Vec<f64>, Vec<[u32; 4]>) {
    let mut points = shape.points.as_ref().clone();
    let mut subpaths = shape.subpaths.clone();
    for grow in shape.grows.iter().filter(|g| g.frame <= frame) {
        let added = (grow.tail.len() / (TAKE_DIMS * 4)) as u32;
        points.extend_from_slice(&grow.tail);
        if let Some(last) = subpaths.last_mut() {
            last[1] += added;
            last[2] = grow.closed as u32;
        }
    }
    (points, subpaths)
}

/// Scene x, y of every control point: `M1·p1 (+ M2·p2)`, plus `offset`.
fn place(
    p1: &[f64],
    m1: [f64; 12],
    term2: Option<(&[f64], [f64; 12])>,
    offset: [f64; 2],
) -> Vec<f64> {
    let apply = |m: &[f64; 12], p: &[f64]| -> [f64; 2] {
        [
            m[0] * p[0] + m[1] * p[1] + m[2] * p[2] + m[3],
            m[4] * p[0] + m[5] * p[1] + m[6] * p[2] + m[7],
        ]
    };

    p1.as_chunks::<TAKE_DIMS>()
        .0
        .iter()
        .enumerate()
        .flat_map(|(j, p)| {
            let mut xy = apply(&m1, p);
            if let Some((p2, m2)) = term2 {
                let q = apply(&m2, &p2[j * TAKE_DIMS..j * TAKE_DIMS + TAKE_DIMS]);
                xy = [xy[0] + q[0], xy[1] + q[1]];
            }
            [xy[0] + offset[0], xy[1] + offset[1]]
        })
        .collect()
}

/// The part of each subpath inside the reveal window `[lo, hi]` (in curve index + t).
fn reveal(points: &[f64], subpaths: &[[u32; 4]], lo: f64, hi: f64) -> (Vec<f64>, Vec<Subpath>) {
    const CURVE: usize = 8;
    let mut out = Vec::with_capacity(points.len());
    let mut out_subpaths = Vec::with_capacity(subpaths.len());

    for &[first, end, closed, _] in subpaths {
        let start_point = out.len() / 2;
        for c in first..end {
            let curve = &points[CURVE * c as usize..CURVE * (c as usize + 1)];
            let (a, b) = (
                (lo - c as f64).clamp(0.0, 1.0),
                (hi - c as f64).clamp(0.0, 1.0),
            );
            if b <= a {
                continue;
            }
            out.extend(ops::partial_points(curve, a, b));
        }

        let end_point = out.len() / 2;
        if end_point > start_point {
            out_subpaths.push(Subpath {
                start: start_point,
                end: end_point,
                closed: closed != 0 && lo <= first as f64 && hi >= end as f64,
            });
        }
    }
    (out, out_subpaths)
}

fn cap_of(flags: u64) -> Cap {
    match (flags >> CAP_SHIFT) & TWO_BITS {
        1 => Cap::Round,
        2 => Cap::Square,
        _ => Cap::Butt,
    }
}

fn join_of(flags: u64) -> Join {
    match (flags >> JOINT_SHIFT) & TWO_BITS {
        1 => Join::Round,
        2 => Join::Bevel,
        _ => Join::Miter,
    }
}

/// The state a record shows; `None` for records that are neither paths nor pictures.
fn state_of(
    take: &Take,
    rec: &Record,
    frame: u64,
    center: [f64; 2],
    textures: &mut Textures,
) -> Option<NodeState> {
    if let Some(path) = path_state(take, rec, frame, center) {
        return Some(NodeState::Path(path));
    }
    image_state(take, rec, center, textures).map(NodeState::Image)
}

/// The picture a textured mesh record shows, placed by the mesh's first triangle: its
/// vertices and their texture coordinates fix the affine map from pixels to the scene.
///
/// Example: ManimGX's ImageMobject is a quad, uv (0, 0) at its top left, (1, 1) at its
/// bottom right.
fn image_state(
    take: &Take,
    rec: &Record,
    center: [f64; 2],
    textures: &mut Textures,
) -> Option<ImageState> {
    const DEGENERATE: f64 = 1e-12;

    let mesh = take.meshes.get(&rec.key(KEY1))?;
    let texture_key = rec.key(TEXTURE_KEY);
    let texture = take.textures.get(&texture_key)?;
    let &[i0, i1, i2] = mesh.triangles.first_chunk::<3>()?;

    let offset = if rec.overlay() { center } else { [0.0, 0.0] };
    let placed = place(&mesh.points, rec.matrix(M1), None, offset);
    let point = |i: u32| -> Option<[f64; 2]> {
        let i = i as usize * 2;
        Some([*placed.get(i)?, *placed.get(i + 1)?])
    };
    let uv = |i: u32| -> Option<[f64; 2]> {
        let i = i as usize * 2;
        Some([*mesh.uvs.get(i)?, *mesh.uvs.get(i + 1)?])
    };
    let (p0, p1, p2) = (point(i0)?, point(i1)?, point(i2)?);
    let (q0, q1, q2) = (uv(i0)?, uv(i1)?, uv(i2)?);

    // scene = p0 + A (uv - q0), A solved from the triangle's two edges
    let (e1, e2) = (
        [p1[0] - p0[0], p1[1] - p0[1]],
        [p2[0] - p0[0], p2[1] - p0[1]],
    );
    let (d1, d2) = (
        [q1[0] - q0[0], q1[1] - q0[1]],
        [q2[0] - q0[0], q2[1] - q0[1]],
    );
    let det = d1[0] * d2[1] - d2[0] * d1[1];
    if det.abs() < DEGENERATE {
        return None;
    }
    let a00 = (e1[0] * d2[1] - e2[0] * d1[1]) / det;
    let a01 = (e2[0] * d1[0] - e1[0] * d2[0]) / det;
    let a10 = (e1[1] * d2[1] - e2[1] * d1[1]) / det;
    let a11 = (e2[1] * d1[0] - e1[1] * d2[0]) / det;

    // A pixel (x, y) has uv (x / width, y / height).
    let (w, h) = (texture.width as f64, texture.height as f64);
    let transform = [
        a00 / w,
        a10 / w,
        a01 / h,
        a11 / h,
        p0[0] - a00 * q0[0] - a01 * q0[1],
        p0[1] - a10 * q0[0] - a11 * q0[1],
    ];

    // The paint's opacity multiplies the picture's (ManimGX: texel × colour alpha).
    let paint = mix_rgba(rec.rgba(FILL), rec.rgba(FILL2), rec.f(DASH + 3));
    Some(ImageState {
        texture: textures.index(texture_key, texture),
        transform,
        opacity: paint[3],
        seen: rec.seen(),
    })
}

/// The pictures of a slide, each once, by texture key.
#[derive(Default)]
struct Textures {
    textures: Vec<Texture>,
    index: HashMap<u64, usize>,
}

impl Textures {
    fn index(&mut self, key: u64, texture: &read::Texture) -> usize {
        if let Some(&i) = self.index.get(&key) {
            return i;
        }
        self.textures.push(Texture {
            width: texture.width,
            height: texture.height,
            rgba: texture.rgba.clone(),
            prepared: OnceLock::new(),
        });
        self.index.insert(key, self.textures.len() - 1);
        self.textures.len() - 1
    }
}

/// The state a path record shows; `None` for records that are not paths.
fn path_state(take: &Take, rec: &Record, frame: u64, center: [f64; 2]) -> Option<PathState> {
    let shape = take.shapes.get(&rec.key(KEY1))?;
    let (p1, subpaths) = grown(shape, frame);

    let p2 = take.shapes.get(&rec.key(KEY2)).map(|s| grown(s, frame).0);
    let term2 = p2
        .as_deref()
        .filter(|p2| p2.len() == p1.len())
        .map(|p2| (p2, rec.matrix(M2)));
    // Records fixed in the frame are placed around its center.
    let offset = if rec.overlay() { center } else { [0.0, 0.0] };
    let placed = place(&p1, rec.matrix(M1), term2, offset);

    let (lo, hi) = (rec.f(PARAMS), rec.f(PARAMS + 1));
    let (points, subpaths) = reveal(&placed, &subpaths, lo, hi);

    let fill = paint_rows(take, rec, FILL, FILL2, FILL_ROWS, FILL_ROWS2);
    let stroke = paint_rows(take, rec, STROKE, STROKE2, STROKE_ROWS, STROKE_ROWS2);
    let background = mix_rgba(rec.rgba(BACKGROUND), rec.rgba(BACKGROUND2), rec.f(DASH + 3));
    let background_width = rec.f(PARAMS + 3);
    let gradient = (fill.len() > 4 || stroke.len() > 4).then(|| {
        [
            rec.f(GRADIENT_A) + offset[0],
            rec.f(GRADIENT_A + 1) + offset[1],
            rec.f(GRADIENT_B) + offset[0],
            rec.f(GRADIENT_B + 1) + offset[1],
        ]
    });

    Some(PathState {
        points,
        subpaths,
        fill,
        stroke,
        stroke_width: rec.f(PARAMS + 2),
        background: (background_width > 0.0 && background[3] > 0.0).then(|| background.to_vec()),
        background_width,
        gradient,
        join: join_of(rec.key(FLAGS)),
        cap: cap_of(rec.key(FLAGS)),
        seen: rec.seen(),
    })
}

/// Whether a slot can blend from `a` to `b`: the same shape or picture, just moved or
/// recolored.
fn blendable(a: &NodeState, b: &NodeState) -> bool {
    match (a, b) {
        (NodeState::Path(a), NodeState::Path(b)) => paths_blendable(a, b),
        (NodeState::Image(a), NodeState::Image(b)) => a.texture == b.texture && a.seen == b.seen,
        _ => false,
    }
}

fn paths_blendable(a: &PathState, b: &PathState) -> bool {
    a.points.len() == b.points.len()
        && a.subpaths == b.subpaths
        && a.fill.len() == b.fill.len()
        && a.stroke.len() == b.stroke.len()
        && a.background.as_ref().map(Vec::len) == b.background.as_ref().map(Vec::len)
        && a.gradient.is_some() == b.gradient.is_some()
        && a.join == b.join
        && a.cap == b.cap
        && a.seen == b.seen
}

/// States, deduplicated by their exact numbers.
#[derive(Default)]
struct States {
    states: Vec<NodeState>,
    index: HashMap<Vec<u64>, usize>,
}

/// A state's exact numbers, as a key.
fn state_key(state: &NodeState) -> Vec<u64> {
    const PATH: u64 = 0;
    const IMAGE: u64 = 1;

    match state {
        NodeState::Path(path) => [PATH].into_iter().chain(path_key(path)).collect(),
        NodeState::Image(image) => [IMAGE, image.texture as u64, image.seen as u64]
            .into_iter()
            .chain(image.transform.iter().map(|v| v.to_bits()))
            .chain([image.opacity.to_bits()])
            .collect(),
    }
}

fn path_key(state: &PathState) -> Vec<u64> {
    state
        .points
        .iter()
        .chain(&state.fill)
        .chain(&state.stroke)
        .chain(state.background.iter().flatten())
        .chain(state.gradient.iter().flatten())
        .chain([state.stroke_width, state.background_width].iter())
        .map(|v| v.to_bits())
        .chain(
            state
                .subpaths
                .iter()
                .flat_map(|s| [s.start as u64, s.end as u64, s.closed as u64]),
        )
        .chain([
            state.join as u64,
            state.cap as u64,
            state.seen as u64,
            state.points.len() as u64,
        ])
        .collect()
}

impl States {
    fn add(&mut self, state: NodeState) -> usize {
        let key = state_key(&state);
        if let Some(&i) = self.index.get(&key) {
            return i;
        }
        self.states.push(state);
        self.index.insert(key, self.states.len() - 1);
        self.states.len() - 1
    }

    fn get(&self, i: usize) -> &NodeState {
        &self.states[i]
    }
}

/// Drop keyframes that change nothing: same state as the one before, unless motion starts there.
fn compress(track: Vec<Keyframe>) -> Vec<Keyframe> {
    let mut out: Vec<Keyframe> = Vec::with_capacity(track.len());
    for (i, keyframe) in track.iter().enumerate() {
        if let Some(previous) = out.last()
            && previous.state == keyframe.state
        {
            let next = track.get(i + 1);
            let starts_motion =
                next.is_some_and(|n| n.ease != Ease::Step && n.state != keyframe.state);
            if !starts_motion {
                continue;
            }
        }
        out.push(keyframe.clone());
    }
    out
}

/// Sections as parts: stops where a section begins after one that does not go on by itself,
/// looped parts for the looping types.
fn parts(take: &Take) -> (Vec<f64>, Vec<usize>, &'static str) {
    let mut sections: Vec<(u64, String)> = take
        .notes
        .iter()
        .filter_map(|note| {
            let s = note.get("section")?;
            Some((
                s.get("frame")?.as_u64()?,
                s.get("type")?.as_str()?.to_owned(),
            ))
        })
        .collect();
    sections.sort_by_key(|(frame, _)| *frame);
    if sections.first().is_none_or(|(frame, _)| *frame > 0) {
        sections.insert(0, (0, TYPE_NORMAL.to_owned()));
    }
    // A section without frames is replaced by the next one.
    sections.dedup_by(|later, earlier| {
        let empty = later.0 == earlier.0;
        if empty {
            *earlier = later.clone();
        }
        empty
    });
    sections.retain(|(frame, _)| *frame < take.frames);

    let mut stops = Vec::new();
    let mut loops = Vec::new();
    for (i, (frame, kind)) in sections.iter().enumerate() {
        let looped = SECTION_LOOPS.contains(&kind.as_str());
        if i > 0 && (sections[i - 1].1 != SECTION_SKIP || looped) {
            stops.push(*frame as f64 / take.fps);
        }
        if looped {
            loops.push(stops.len());
        }
    }
    let kind = if sections.last().is_some_and(|(_, k)| k == SECTION_SKIP) {
        TYPE_SKIP
    } else {
        TYPE_NORMAL
    };
    (stops, loops, kind)
}

/// Where a state sits, to tell equal objects apart: the middle of its bounds.
fn anchor(state: &NodeState) -> [f64; 2] {
    let path = match state {
        NodeState::Path(path) => path,
        NodeState::Image(image) => return [image.transform[4], image.transform[5]],
    };
    if path.points.is_empty() {
        return [0.0, 0.0];
    }

    let middle = |axis: usize| {
        let values = path.points.iter().skip(axis).step_by(2);
        let (lo, hi) = values.fold((f64::MAX, f64::MIN), |(lo, hi), &v| (lo.min(v), hi.max(v)));
        (lo + hi) * 0.5
    };
    [middle(0), middle(1)]
}

/// Numbers of an object's ink: fill RGB, then stroke RGB.
const INK: usize = 6;
const RGB: usize = 3;

/// The colours of a state, to tell equal shapes apart; opacity is left out, so a fade
/// keeps its ink.
fn ink(state: &NodeState) -> [f64; INK] {
    let NodeState::Path(path) = state else {
        return [0.0; INK];
    };

    let channel = |rows: &[f64], i: usize| rows.get(i).copied().unwrap_or(0.0);
    std::array::from_fn(|i| match i {
        0..RGB => channel(&path.fill, i),
        _ => channel(&path.stroke, i - RGB),
    })
}

/// What tells a drawn object from the others of its shot.
#[derive(Debug, Clone, Copy)]
struct Object {
    /// Its shapes: equal objects, e.g. the pearls of a stream, share them.
    keys: (u64, u64),
    anchor: [f64; 2],
    /// Its colours: fill RGB, then stroke RGB.
    ink: [f64; INK],
}

impl Object {
    /// Colours closer than this in every channel pass for the same ink, e.g. neighbours of
    /// a stream coloured along its way.
    const SAME_INK: f64 = 0.1;

    /// Whether `other` could be taken for this object: the same shapes in the same ink.
    fn alike(&self, other: &Object) -> bool {
        let same_ink = |(a, b): (&f64, &f64)| (a - b).abs() < Self::SAME_INK;
        self.keys == other.keys && self.ink.iter().zip(&other.ink).all(same_ink)
    }
}

/// Follows the objects from shot to shot, each on its own track.
///
/// A take lists what each frame draws, without saying which record is which object. An object
/// usually keeps its place in the list. A scene that redraws its objects every frame
/// (`always_redraw`) does not: when the first pearl of a stream is dropped, the others move
/// up one place. Blending place to place would then show every pearl sliding back to its
/// neighbour:
///
/// ```text
///  shot n      places:  0   1   2   3          x:  o   o   o   o
///  shot n+1    places:  0   1   2              x:      o   o   o     (first one dropped)
///
///  by place:  place 0 blends o(0) ─► o(1)      one pearl spacing back: wrong
///  followed:  place 0 goes on o(1)'s track     the nearest equal object: right
/// ```
#[derive(Default)]
struct Objects {
    tracks: Vec<Vec<Keyframe>>,
    /// Per track, the object it showed last.
    last: Vec<Object>,
    /// Per track, how far its object moved into the last shot; 0 for one that just appeared.
    steps: Vec<f64>,
    /// Per track, the distance to the nearest object alike of the last shot; infinite for
    /// one without.
    gaps: Vec<f64>,
    /// The tracks the previous shot showed, by place.
    previous: Vec<usize>,
}

impl Objects {
    /// An object keeps the track in its place unless an equal one is this much nearer: two
    /// equal objects passing each other must not swap tracks.
    const PLACE_BIAS: f64 = 2.0;
    /// An object found off its place has moved at most this many of its last steps. A record
    /// further away is another object: ManimGX draws a dropped object once more, on top of
    /// its neighbour, and that copy must not pull the dropped one's track back.
    const REACH: f64 = 2.0;

    /// The state `track` shows now, `None` while it is hidden.
    fn state(&self, track: usize) -> Option<usize> {
        self.tracks[track].last()?.state
    }

    /// The track of the previous shot that `object`, drawn in `place`, goes on: one of an
    /// equal object that `blends` into it, not among the `taken`. `None` for a new object.
    fn follow(
        &self,
        place: usize,
        object: &Object,
        taken: &[usize],
        blends: impl Fn(usize) -> bool,
    ) -> Option<usize> {
        let fits = |track: &usize| {
            self.last[*track].keys == object.keys
                && !taken.contains(track)
                && self.state(*track).is_some_and(&blends)
        };
        let distance = |track: usize| self.distance(track, object);

        // An object standing still in its place: the usual case, found without a search.
        let in_place = self.previous.get(place).copied().filter(fits);
        if let Some(track) = in_place
            && distance(track) == 0.0
        {
            return Some(track);
        }

        // Off its place, only its ink tells the object from the other equal shapes.
        let nearest = self
            .previous
            .iter()
            .copied()
            .filter(fits)
            .filter(|&track| self.last[track].alike(object))
            .min_by(|&a, &b| distance(a).total_cmp(&distance(b)));
        let reaches = |track: usize| distance(track) <= self.reach(track);
        let nearest = nearest.filter(|&track| reaches(track));
        // Nor does an object in place jump further, e.g. a crest born where the list moved
        // its neighbour on.
        let in_place = in_place.filter(|&track| reaches(track));

        match (in_place, nearest) {
            (Some(place), Some(near)) if distance(place) > Self::PLACE_BIAS * distance(near) => {
                Some(near)
            }
            (None, near) => near,
            (place, _) => place,
        }
    }

    /// How far the object of `track` may have moved into this shot: a few of its last steps,
    /// and, for one that stood still or speeds up, up to half the gap to its nearest equal
    /// object; any further and it could as well be that one.
    ///
    /// ```text
    ///  fronts, still:   |     |     |          gap 0.575, reach 0.29
    ///  next shot:     | |     |     |          the one at the left is new
    /// ```
    fn reach(&self, track: usize) -> f64 {
        (Self::REACH * self.steps[track]).max(self.gaps[track] * 0.5)
    }

    /// How far `object` is from what `track` showed last.
    fn distance(&self, track: usize, object: &Object) -> f64 {
        let [x, y] = self.last[track].anchor;
        (x - object.anchor[0]).hypot(y - object.anchor[1])
    }

    /// A hidden track for a new object, or a new one.
    fn free_track(&mut self) -> usize {
        if let Some(track) = (0..self.tracks.len()).find(|&track| self.state(track).is_none()) {
            return track;
        }
        self.tracks.push(Vec::new());
        self.last.push(Object {
            keys: (0, 0),
            anchor: [0.0, 0.0],
            ink: [0.0; INK],
        });
        self.steps.push(0.0);
        self.gaps.push(f64::INFINITY);
        self.tracks.len() - 1
    }

    /// Let `track` show `object` in state `state` from `t` on; `ease` tells whether the track
    /// goes on (linear) or the object is new on it (step).
    fn show(&mut self, track: usize, object: Object, t: f64, state: usize, ease: Ease) {
        self.steps[track] = match ease {
            Ease::Linear => self.distance(track, &object),
            Ease::Step => 0.0,
        };
        self.tracks[track].push(Keyframe {
            t,
            state: Some(state),
            ease,
        });
        self.last[track] = object;
    }

    /// Hide the tracks the shot at `t` did not show, and remember those it did.
    fn end_shot(&mut self, t: f64, shown: &[usize]) {
        for &track in &self.previous {
            if shown.contains(&track) {
                continue;
            }
            self.tracks[track].push(Keyframe {
                t,
                state: None,
                ease: Ease::Step,
            });
        }
        self.previous = shown.to_vec();

        // Gaps between objects alike; grouped, as a shot of text holds many objects.
        let mut groups: HashMap<(u64, u64), Vec<usize>> = HashMap::new();
        for &track in shown {
            groups.entry(self.last[track].keys).or_default().push(track);
        }
        for group in groups.values() {
            for &track in group {
                let anchor = self.last[track];
                self.gaps[track] = group
                    .iter()
                    .filter(|&&other| other != track && self.last[other].alike(&anchor))
                    .map(|&other| self.distance(other, &anchor))
                    .fold(f64::INFINITY, f64::min);
            }
        }
    }
}

pub(super) fn slide_of(take: &Take) -> anyhow::Result<Slide> {
    let first = take.shots.first().expect("a take has shots");
    let frame = frame_of(first)?;
    let center = [frame.cx, frame.cy];

    let mut states = States::default();
    let mut textures = Textures::default();
    let mut objects = Objects::default();
    let mut order: Vec<(f64, Vec<usize>)> = Vec::new();

    for shot in &take.shots {
        let t = shot.first as f64 / take.fps;

        // A slide has one camera frame; drawn through it, a zoom or pan would show wrong.
        if !same_camera(&frame, &frame_of(shot)?) {
            bail!("scenes that move the camera cannot be shown as slides yet");
        }

        // Draw order: the records' order, those fixed in the frame last.
        let mut records: Vec<Record> = shot
            .records
            .as_chunks::<RECORD>()
            .0
            .iter()
            .map(|bytes| Record { bytes })
            .collect();
        records.sort_by_key(Record::overlay);

        let mut shown = Vec::with_capacity(records.len());
        for rec in &records {
            let Some(state) = state_of(take, rec, shot.first, center, &mut textures) else {
                continue;
            };
            let object = Object {
                keys: (rec.key(KEY1), rec.key(KEY2)),
                anchor: anchor(&state),
                ink: ink(&state),
            };
            let index = states.add(state);

            // The object's track goes on, blending; a new object takes a track of its own.
            let blends = |previous| blendable(states.get(previous), states.get(index));
            let (track, ease) = match objects.follow(shown.len(), &object, &shown, blends) {
                Some(track) => (track, Ease::Linear),
                None => (objects.free_track(), Ease::Step),
            };
            objects.show(track, object, t, index, ease);
            shown.push(track);
        }

        objects.end_shot(t, &shown);
        if order.last().is_none_or(|(_, last)| *last != shown) {
            order.push((t, shown));
        }
    }

    let (stops, loops, kind) = parts(take);
    Ok(Slide {
        kind: kind.to_owned(),
        duration: take.frames as f64 / take.fps,
        states: states.states,
        textures: textures.textures,
        tracks: objects.tracks.into_iter().map(compress).collect(),
        order,
        frame,
        background: background_of(first),
        stops,
        loops,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spike() -> Take {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/data/manimslide/take/spike.take"
        );
        Take::read(&std::fs::read(path).unwrap()).unwrap()
    }

    /// A slide has one camera frame, so a take that zooms or pans must not pass as if it
    /// stood still.
    #[test]
    fn moving_camera_is_refused() {
        let mut take = spike();
        assert!(slide_of(&take).is_ok());

        // The last shot zooms in: half the frame width.
        let zoomed = take.shots.last_mut().unwrap();
        zoomed.view[VIEW_PROJECTION] *= 2.0;

        let refused = slide_of(&take).unwrap_err().to_string();
        assert!(refused.contains("camera"), "{refused}");
    }

    /// Crests running outward (`always_redraw`): a new crest is born innermost, moving the
    /// others one place on. In its place was a crest a wavelength away; blending to it would
    /// slide the new crest in from there. It is new: no track goes on to it.
    ///
    /// ```text
    ///  shot n      places:      0     1          x:   (   (
    ///  shot n+1    places:  0   1     2          x:  ( (   (    (place 0 born)
    /// ```
    #[test]
    fn a_new_object_does_not_take_a_far_one_in_its_place() {
        const STEP: f64 = 0.01;
        const WAVELENGTH: f64 = 0.55;
        let crest = |x: f64| Object {
            keys: (1, 2),
            anchor: [x, 0.0],
            ink: [0.0; INK],
        };
        let mut objects = Objects::default();
        for x in [WAVELENGTH, 2.0 * WAVELENGTH] {
            let track = objects.free_track();
            objects.show(track, crest(x - STEP), 0.0, 0, Ease::Step);
            objects.show(track, crest(x), 1.0, 0, Ease::Linear);
        }
        objects.end_shot(1.0, &[0, 1]);

        let born = objects.follow(0, &crest(0.05), &[], |_| true);
        assert_eq!(born, None);
    }

    /// Fronts that stood still start moving as a new one enters on the left: with no pace
    /// to go by, only the gap to its neighbours bounds how far a front moved.
    #[test]
    fn still_objects_are_followed_when_one_enters_before_them() {
        const STEP: f64 = 0.01;
        const SPACING: f64 = 0.575;
        let front = |x: f64| Object {
            keys: (1, 2),
            anchor: [x, 0.0],
            ink: [0.0; INK],
        };
        let mut objects = Objects::default();
        let xs = [SPACING, 2.0 * SPACING, 3.0 * SPACING];
        let mut shown = Vec::new();
        for x in xs {
            let track = objects.free_track();
            objects.show(track, front(x), 0.0, 0, Ease::Step);
            shown.push(track);
        }
        objects.end_shot(0.0, &shown);

        // Shot 2: a new front at place 0, the others one place on and a step further.
        let entered = objects.follow(0, &front(STEP), &[], |_| true);
        assert_eq!(entered, None);
        let mut taken = vec![objects.free_track()];
        for (place, x) in xs.iter().enumerate() {
            let track = objects.follow(place + 1, &front(x + STEP), &taken, |_| true);
            assert_eq!(track, Some(shown[place]), "front {place}");
            taken.push(shown[place]);
        }
    }

    /// Two arrow heads at one spot, e.g. a phasor ending where the sum ends, redrawn every
    /// frame. They differ in colour, so neither can be taken for the other, however near:
    /// each goes on in its place, as far as it moved.
    ///
    /// ```text
    ///  shot n      >>            red and black head, 0.02 apart
    ///  shot n+1          >>      both 0.3 on: further than the gap between them
    /// ```
    #[test]
    fn near_objects_of_other_ink_are_followed() {
        const GAP: f64 = 0.02;
        const MOVE: f64 = 0.3;
        const RED: [f64; INK] = [0.7, 0.3, 0.2, 0.7, 0.3, 0.2];
        const BLACK: [f64; INK] = [0.1; INK];
        let head = |x: f64, ink: [f64; INK]| Object {
            keys: (1, 2),
            anchor: [x, 0.0],
            ink,
        };
        let mut objects = Objects::default();
        let mut shown = Vec::new();
        for (x, ink) in [(0.0, RED), (GAP, BLACK)] {
            let track = objects.free_track();
            objects.show(track, head(x, ink), 0.0, 0, Ease::Step);
            shown.push(track);
        }
        objects.end_shot(0.0, &shown);

        let red = objects.follow(0, &head(MOVE, RED), &[], |_| true);
        assert_eq!(red, Some(shown[0]));
        let black = objects.follow(1, &head(GAP + MOVE, BLACK), &shown[..1], |_| true);
        assert_eq!(black, Some(shown[1]));
    }
}
