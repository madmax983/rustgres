//! v2.44: minimal geometric types (PG19 point / box / circle),
//! carried as canonical-text `Value::Text` (see storage::ColType).
//! Input parsing follows PG's point_in / box_in / circle_in
//! (geo_ops.c): points are `(x, y)`, boxes are two points in either
//! order (stored high-corner first), circles are `<(x, y), r>` or
//! `(x, y), r` / a bare point (radius 0). Output rendering uses
//! PG's float8out discipline via Rust's shortest-round-trip f64
//! Display, which agrees with PG on the values the regression
//! suites exercise (integral and short-decimal coordinates).
use super::*;

/// PG float8 rendering for geometry output (geo_ops.c uses
/// float8out_internal with extra_float_digits handling; the
/// canonical stored text only ever carries values this renders).
pub(crate) fn geo_f64(v: f64) -> String {
    if v == 0.0 {
        return "0".to_string();
    }
    // v2.58: render exactly like PG float8out, honoring the session
    // extra_float_digits installed per statement (geometry.sql SETs
    // it to -3, circle.sql to -1): delegate to Value::Float's text
    // rendering, which implements float8out_internal's discipline.
    Value::Float(v)
        .to_text()
        .unwrap_or_else(|| format!("{}", v))
}

fn parse_f64(s: &str) -> Option<f64> {
    let t = s.trim();
    match t {
        "Infinity" | "infinity" | "+Infinity" => Some(f64::INFINITY),
        "-Infinity" => Some(f64::NEG_INFINITY),
        "NaN" | "nan" => Some(f64::NAN),
        _ => t.parse::<f64>().ok(),
    }
}

/// Parse one point body `x, y` (no surrounding parens required).
fn parse_point_body(s: &str) -> Option<(f64, f64)> {
    let mut it = s.split(',');
    let x = parse_f64(it.next()?)?;
    let y = parse_f64(it.next()?)?;
    if it.next().is_some() {
        return None;
    }
    Some((x, y))
}

pub(crate) fn point_to_text(x: f64, y: f64) -> String {
    format!("({},{})", geo_f64(x), geo_f64(y))
}

/// PG point_in: `(x, y)` or `x, y`.
pub(crate) fn parse_point(s: &str) -> Option<(f64, f64)> {
    let t = s.trim();
    let inner = if t.starts_with('(') && t.ends_with(')') {
        &t[1..t.len() - 1]
    } else {
        t
    };
    parse_point_body(inner)
}

pub(crate) fn canonical_point(s: &str) -> Option<String> {
    let (x, y) = parse_point(s)?;
    Some(point_to_text(x, y))
}

/// A box as (high, low) corners, PG's stored order.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct GeoBox {
    pub hx: f64,
    pub hy: f64,
    pub lx: f64,
    pub ly: f64,
}

/// PG box_in: `(x1, y1), (x2, y2)` or `(x1, y1, x2, y2)` (a single
/// parenthesized list of four numbers), normalized so the first
/// corner is the high one.
pub(crate) fn parse_box(s: &str) -> Option<GeoBox> {
    let t = s.trim();
    // Point extraction: any parenthesized groups are points (this
    // covers "((x,y),(x,y))" and the canonical "(x,y),(x,y)"); a
    // single 4-number list (optionally parenthesized) is two
    // points back to back.
    let pts: Vec<(f64, f64)> = if t.contains('(') && t.matches('(').count() >= 2 {
        let mut out = Vec::new();
        let mut rest = t;
        // Tolerate one outer wrapper pair.
        if rest.starts_with("((") && rest.ends_with("))") {
            rest = &rest[1..rest.len() - 1];
        }
        loop {
            let rest_t = rest.trim_start();
            if rest_t.is_empty() {
                break;
            }
            if !rest_t.starts_with('(') {
                return None;
            }
            let close = rest_t.find(')')?;
            out.push(parse_point_body(&rest_t[1..close])?);
            rest = &rest_t[close + 1..];
            let rest_t2 = rest.trim_start();
            if let Some(r2) = rest_t2.strip_prefix(',') {
                rest = r2;
            } else if rest_t2.starts_with('(') {
                // v2.58: PG path_decode makes the comma between
                // pairs optional, so box_in accepts the adjacent
                // form "(0,0)(0,100)".
                rest = rest_t2;
            } else if !rest_t2.is_empty() {
                return None;
            } else {
                rest = rest_t2;
            }
        }
        out
    } else if t.starts_with('(') && t.ends_with(')') && t.matches(',').count() == 3 {
        let inner = &t[1..t.len() - 1];
        let nums: Vec<&str> = inner.split(',').collect();
        vec![
            (parse_f64(nums[0])?, parse_f64(nums[1])?),
            (parse_f64(nums[2])?, parse_f64(nums[3])?),
        ]
    } else {
        // Bare `x1, y1, x2, y2` or two points separated by comma at
        // top level with parens handled above; try the 4-number form.
        let nums: Vec<&str> = t.split(',').collect();
        if nums.len() != 4 {
            return None;
        }
        vec![
            (parse_f64(nums[0])?, parse_f64(nums[1])?),
            (parse_f64(nums[2])?, parse_f64(nums[3])?),
        ]
    };
    if pts.len() != 2 {
        return None;
    }
    let (ax, ay) = pts[0];
    let (bx, by) = pts[1];
    Some(GeoBox {
        hx: ax.max(bx),
        hy: ay.max(by),
        lx: ax.min(bx),
        ly: ay.min(by),
    })
}

pub(crate) fn box_to_text(b: &GeoBox) -> String {
    // PG box_out: "(high),(low)" with no outer wrapper.
    format!(
        "{},{}",
        point_to_text(b.hx, b.hy),
        point_to_text(b.lx, b.ly)
    )
}

pub(crate) fn canonical_box(s: &str) -> Option<String> {
    Some(box_to_text(&parse_box(s)?))
}

/// A circle: center + radius.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct GeoCircle {
    pub cx: f64,
    pub cy: f64,
    pub r: f64,
}

/// True when `t` is one fully parenthesized string: it starts
/// with '(' and ends with ')', and the depth of that first '('
/// returns to zero only at the final character.
fn fully_parenthesized(t: &str) -> bool {
    if !t.starts_with('(') || !t.ends_with(')') {
        return false;
    }
    let mut depth: i32 = 0;
    let n = t.chars().count();
    for (i, c) in t.chars().enumerate() {
        match c {
            '(' => depth += 1,
            ')' => depth -= 1,
            _ => {}
        }
        if depth == 0 && i + 1 < n {
            return false;
        }
        if depth < 0 {
            return false;
        }
    }
    depth == 0
}

/// PG circle_in: `<(x, y), r>`, `((x, y), r)`, `(x, y), r`, or a
/// bare point / `(x, y)` (radius 0). v2.58: rewritten around a
/// wrapper-stripping scan so the spaced / nested forms PG accepts
/// all parse — `((1,2),100)`, ` ( ( 1 , 2 ) , 3 ) `,
/// ` < ( 100 , 1 ) , 115 > ` (circle.sql) — while the suite's bad
/// forms still fail: unbalanced `<(100,200),10`, trailing junk
/// `<(100,200),10> x`, `1abc,3,5`, and the nested-pair
/// `(3,(1,2),3)`. PG requires the radius in circle_in proper; the
/// radius-0 bare-point form is kept from v2.44 (the point->circle
/// reading other code relies on). A negative radius is invalid
/// (NaN is not: PG accepts it, and `r < 0.0` is false for NaN).
pub(crate) fn parse_circle(s: &str) -> Option<GeoCircle> {
    let mut t = s.trim();
    if t.starts_with('<') {
        // The angle-bracket form must be closed by the final '>'.
        t = t.strip_prefix('<')?.strip_suffix('>')?.trim();
    }
    // One fully-wrapping paren pair is decorative: `((x,y),r)` and
    // ` ( ( x , y ) , r ) ` reduce to `(x,y),r`.
    if fully_parenthesized(t) {
        t = t[1..t.len() - 1].trim();
    }
    // The center: a parenthesized point, or the first two numbers
    // of a flat comma list.
    let (cx, cy, rest) = if t.starts_with('(') {
        let close = t.find(')')?;
        let (x, y) = parse_point_body(&t[1..close])?;
        (x, y, t[close + 1..].trim())
    } else {
        let mut parts = t.splitn(3, ',');
        let x = parse_f64(parts.next()?)?;
        let y = parse_f64(parts.next()?)?;
        (x, y, parts.next().unwrap_or("").trim())
    };
    if rest.is_empty() {
        return Some(GeoCircle { cx, cy, r: 0.0 });
    }
    // What remains must be exactly `, <radius>` (or, from the flat
    // splitn form, the bare radius).
    let r = parse_f64(rest.strip_prefix(',').unwrap_or(rest).trim())?;
    if r < 0.0 {
        return None;
    }
    Some(GeoCircle { cx, cy, r })
}

pub(crate) fn circle_to_text(c: &GeoCircle) -> String {
    format!("<{},{}>", point_to_text(c.cx, c.cy), geo_f64(c.r))
}

pub(crate) fn canonical_circle(s: &str) -> Option<String> {
    Some(circle_to_text(&parse_circle(s)?))
}

/// Validate + canonicalize a text input for a geometric column /
/// cast target (PG's *_in functions). Error text follows geo_ops.c.
/// v2.49: polygon points from any PG polygon_in surface form —
/// `((x,y),...)`, `(x,y),(x,y)`, or the flat `x,y,x,y` sequence
/// (geo_ops.c poly_in accepts all three; the flat form is how the
/// create_index suite writes its two-point polygons).
pub(crate) fn parse_polygon(s: &str) -> Option<Vec<(f64, f64)>> {
    // PG poly_in rejects unbalanced parentheses outright (the
    // polygon suite's '(0,1,2,3' must be 22P02, not a 2-point
    // polygon); the number scan below is paren-blind, so gate it.
    {
        let t = s.trim();
        let opens = t.matches('(').count();
        let closes = t.matches(')').count();
        if opens != closes || (opens > 0 && !t.ends_with(')')) {
            return None;
        }
    }
    let mut nums: Vec<f64> = Vec::new();
    let mut cur = String::new();
    let mut chars = s.chars().peekable();
    let flush = |cur: &mut String, nums: &mut Vec<f64>| -> Option<()> {
        if !cur.is_empty() {
            nums.push(cur.parse::<f64>().ok()?);
            cur.clear();
        }
        Some(())
    };
    while let Some(c) = chars.next() {
        if c.is_ascii_digit() || c == '.' || c == 'e' || c == 'E' {
            cur.push(c);
        } else if (c == '-' || c == '+') && (cur.is_empty() || cur.ends_with(['e', 'E'])) {
            cur.push(c);
        } else if c == '(' || c == ')' || c == ',' || c.is_whitespace() {
            flush(&mut cur, &mut nums)?;
        } else {
            return None;
        }
    }
    flush(&mut cur, &mut nums)?;
    // v2.58: PG poly_in accepts a degenerate single-point polygon
    // (polygon.sql inserts '(0.0,0.0)' and expects it back as
    // '((0,0))'; pair_count only requires one pair), so the floor
    // is one point, not two. '0.0' (one number) and '(0,1,2)'
    // (an odd count) still fail.
    if nums.len() < 2 || nums.len() % 2 != 0 {
        return None;
    }
    Some(nums.chunks(2).map(|p| (p[0], p[1])).collect())
}

pub(crate) fn polygon_to_text(pts: &[(f64, f64)]) -> String {
    let inner: Vec<String> = pts
        .iter()
        .map(|(x, y)| format!("({},{})", geo_f64(*x), geo_f64(*y)))
        .collect();
    format!("({})", inner.join(","))
}

pub(crate) fn canonical_polygon(s: &str) -> Option<String> {
    parse_polygon(s).map(|pts| polygon_to_text(&pts))
}

/// The polygon's bounding box (PG stores it as boundbox).
pub(crate) fn polygon_bbox(pts: &[(f64, f64)]) -> GeoBox {
    let mut b = GeoBox {
        hx: f64::NEG_INFINITY,
        hy: f64::NEG_INFINITY,
        lx: f64::INFINITY,
        ly: f64::INFINITY,
    };
    for (x, y) in pts {
        b.hx = b.hx.max(*x);
        b.hy = b.hy.max(*y);
        b.lx = b.lx.min(*x);
        b.ly = b.ly.min(*y);
    }
    b
}

/* ----------------------------------------------------------------
 * v2.58: reusable point / lseg / path arithmetic helpers, ported
 * from geo_ops.c. Points are plain (x, y) tuples throughout this
 * module; these are the pure building blocks other exec code (and
 * the builtins below) compose.
 * ---------------------------------------------------------------- */

/// PG's fuzzy float equality (geo_decls.h FPeq, EPSILON 1e-6):
/// exact equality, or within EPSILON. (NaN never FPeq's, matching
/// the C macro's arithmetic.)
pub(crate) fn fp_eq(a: f64, b: f64) -> bool {
    a == b || (a - b).abs() <= 1.0e-6
}

/// v2.58: PG point_eq_point — if any coordinate is NaN, insist on
/// float8_eq (exact, NaN=NaN) for both coordinates; else FPeq.
pub(crate) fn point_eq_pt(a: (f64, f64), b: (f64, f64)) -> bool {
    if a.0.is_nan() || a.1.is_nan() || b.0.is_nan() || b.1.is_nan() {
        let fe = |x: f64, y: f64| (x.is_nan() && y.is_nan()) || x == y;
        return fe(a.0, b.0) && fe(a.1, b.1);
    }
    fp_eq(a.0, b.0) && fp_eq(a.1, b.1)
}

/// PG float8 ordering for comparison keys (float8_cmp discipline):
/// NaN sorts above every non-NaN value and equals NaN.
#[allow(dead_code)]
pub(crate) fn geo_f64_cmp(a: f64, b: f64) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    match (a.is_nan(), b.is_nan()) {
        (true, true) => Ordering::Equal,
        (true, false) => Ordering::Greater,
        (false, true) => Ordering::Less,
        (false, false) => a.partial_cmp(&b).unwrap_or(Ordering::Equal),
    }
}

/// geo_ops.c point_add_point: (x1+x2, y1+y2).
pub(crate) fn point_add(a: (f64, f64), b: (f64, f64)) -> (f64, f64) {
    (a.0 + b.0, a.1 + b.1)
}

/// geo_ops.c point_sub_point: (x1-x2, y1-y2).
pub(crate) fn point_sub(a: (f64, f64), b: (f64, f64)) -> (f64, f64) {
    (a.0 - b.0, a.1 - b.1)
}

/// geo_ops.c point_mul_point: complex multiplication,
/// (x1*x2 - y1*y2, x1*y2 + y1*x2).
pub(crate) fn point_mul(a: (f64, f64), b: (f64, f64)) -> (f64, f64) {
    (a.0 * b.0 - a.1 * b.1, a.0 * b.1 + a.1 * b.0)
}

/// geo_ops.c point_div_point: complex division,
/// ((x1*x2 + y1*y2) / d, (y1*x2 - x1*y2) / d) with
/// d = x2^2 + y2^2 (division by (0,0) yields NaN/Inf via f64
/// division, as PG's float8_div does not special-case it here).
pub(crate) fn point_div(a: (f64, f64), b: (f64, f64)) -> (f64, f64) {
    let d = b.0 * b.0 + b.1 * b.1;
    ((a.0 * b.0 + a.1 * b.1) / d, (a.1 * b.0 - a.0 * b.1) / d)
}

/// geo_ops.c point_dt: Euclidean distance between two points.
pub(crate) fn dist_point_point(a: (f64, f64), b: (f64, f64)) -> f64 {
    (a.0 - b.0).hypot(a.1 - b.1)
}

/// geo_ops.c point_sl (point_slope): slope of the line through
/// two points. PG returns +Infinity when the points are FPeq in x
/// (a vertical line — including identical points), 0.0 when FPeq
/// in y, else (y1-y2)/(x1-x2). It is NOT NULL and NOT DBL_MAX.
pub(crate) fn point_slope(a: (f64, f64), b: (f64, f64)) -> f64 {
    if fp_eq(a.0, b.0) {
        return f64::INFINITY;
    }
    if fp_eq(a.1, b.1) {
        return 0.0;
    }
    (a.1 - b.1) / (a.0 - b.0)
}

/// geo_ops.c point_horiz: the two points are horizontally aligned
/// (FPeq y coordinates).
pub(crate) fn point_horiz(a: (f64, f64), b: (f64, f64)) -> bool {
    fp_eq(a.1, b.1)
}

/// geo_ops.c point_vert: the two points are vertically aligned
/// (FPeq x coordinates).
pub(crate) fn point_vert(a: (f64, f64), b: (f64, f64)) -> bool {
    fp_eq(a.0, b.0)
}

/// Distance from a point to the INFINITE line through `a` and
/// `b` (the dist_pl / line_closept_point geometry). A degenerate
/// line (a == b) degrades to the point distance.
#[allow(dead_code)]
pub(crate) fn dist_point_line(pt: (f64, f64), a: (f64, f64), b: (f64, f64)) -> f64 {
    let len = dist_point_point(a, b);
    if len == 0.0 {
        return dist_point_point(pt, a);
    }
    ((b.1 - a.1) * pt.0 - (b.0 - a.0) * pt.1 + b.0 * a.1 - b.1 * a.0).abs() / len
}

/// Closest point to `pt` on the infinite line through `a` and
/// `b` (orthogonal projection, clamped nowhere). A degenerate
/// line returns `a`.
#[allow(dead_code)]
pub(crate) fn closest_point_on_line(pt: (f64, f64), a: (f64, f64), b: (f64, f64)) -> (f64, f64) {
    let (dx, dy) = (b.0 - a.0, b.1 - a.1);
    let denom = dx * dx + dy * dy;
    if denom == 0.0 {
        return a;
    }
    let t = ((pt.0 - a.0) * dx + (pt.1 - a.1) * dy) / denom;
    (a.0 + t * dx, a.1 + t * dy)
}

/// Closest point to `pt` on the SEGMENT a-b (geo_ops.c
/// lseg_closept_point: project onto the segment's line, then the
/// segment bounds decide — PG routes through a perpendicular line
/// intersection and falls back to the nearer endpoint when the
/// intersection is off-segment, which is exactly this clamp).
pub(crate) fn closest_point_on_lseg(pt: (f64, f64), a: (f64, f64), b: (f64, f64)) -> (f64, f64) {
    let (dx, dy) = (b.0 - a.0, b.1 - a.1);
    let denom = dx * dx + dy * dy;
    if denom == 0.0 {
        return a;
    }
    let t = (((pt.0 - a.0) * dx + (pt.1 - a.1) * dy) / denom).clamp(0.0, 1.0);
    (a.0 + t * dx, a.1 + t * dy)
}

/// geo_ops.c dist_ps: distance from a point to a line segment.
pub(crate) fn dist_point_lseg(pt: (f64, f64), a: (f64, f64), b: (f64, f64)) -> f64 {
    dist_point_point(pt, closest_point_on_lseg(pt, a, b))
}

/// geo_ops.c lseg_contain_point (the `@` on-point test behind
/// on_ps): pt is on the segment iff dist(pt,a) + dist(pt,b) is
/// FPeq to dist(a,b).
pub(crate) fn point_on_lseg(pt: (f64, f64), a: (f64, f64), b: (f64, f64)) -> bool {
    fp_eq(
        dist_point_point(pt, a) + dist_point_point(pt, b),
        dist_point_point(a, b),
    )
}

/// geo_ops.c lseg_length / point_dt over the endpoints.
pub(crate) fn lseg_length(a: (f64, f64), b: (f64, f64)) -> f64 {
    dist_point_point(a, b)
}

/// geo_ops.c box_wd / box_ht / box_ar.
pub(crate) fn box_width(b: &GeoBox) -> f64 {
    b.hx - b.lx
}

pub(crate) fn box_height(b: &GeoBox) -> f64 {
    b.hy - b.ly
}

pub(crate) fn box_area(b: &GeoBox) -> f64 {
    box_width(b) * box_height(b)
}

/// geo_ops.c box_cn: the box center point.
pub(crate) fn box_center(b: &GeoBox) -> (f64, f64) {
    ((b.hx + b.lx) / 2.0, (b.hy + b.ly) / 2.0)
}

/// geo_ops.c circle_ar: pi * r^2.
pub(crate) fn circle_area(c: &GeoCircle) -> f64 {
    c.r * c.r * std::f64::consts::PI
}

/// Shoelace area of a point ring — geo_ops.c path_area's formula
/// (sum of x_i*y_j - y_i*x_j over closing edges, |sum| / 2). PG
/// applies it to closed paths; a polygon is a closed path, so
/// this is also the polygon area.
pub(crate) fn polygon_area(pts: &[(f64, f64)]) -> f64 {
    let mut area = 0.0f64;
    for i in 0..pts.len() {
        let j = (i + 1) % pts.len();
        area += pts[i].0 * pts[j].1;
        area -= pts[i].1 * pts[j].0;
    }
    area.abs() / 2.0
}

/// geo_ops.c poly_center: PG converts the polygon to a circle
/// (poly_to_circle) and returns its center — the plain average
/// of the vertices, NOT the bounding-box center. (Verified in
/// geo_ops.c: poly_center -> poly_to_circle, which sums the
/// points and divides by npts.)
pub(crate) fn polygon_center(pts: &[(f64, f64)]) -> (f64, f64) {
    if pts.is_empty() {
        return (0.0, 0.0);
    }
    let (mut sx, mut sy) = (0.0f64, 0.0f64);
    for p in pts {
        sx += p.0;
        sy += p.1;
    }
    let n = pts.len() as f64;
    (sx / n, sy / n)
}

/// geo_ops.c poly_to_circle's radius: the average distance from
/// the center (polygon_center) to the vertices.
pub(crate) fn polygon_avg_radius(pts: &[(f64, f64)]) -> f64 {
    if pts.is_empty() {
        return 0.0;
    }
    let c = polygon_center(pts);
    let sum: f64 = pts.iter().map(|p| dist_point_point(*p, c)).sum();
    sum / pts.len() as f64
}

/// Comparison key for boxes. PG has NO box btree comparator
/// (geo_ops.c defines no box_cmp): the box relational operators
/// compare box_ar ONLY (box_lt/box_gt/box_eq/...), so two
/// different boxes with equal area are "equal" to PG's relops.
/// This key keeps area as the primary key (PG's semantics) and
/// breaks ties on the stored corners (high, then low — box_same's
/// comparison order) so callers get a usable total order.
#[allow(dead_code)]
pub(crate) fn box_cmp(a: &GeoBox, b: &GeoBox) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    geo_f64_cmp(box_area(a), box_area(b))
        .then_with(|| geo_f64_cmp(a.hx, b.hx))
        .then_with(|| geo_f64_cmp(a.hy, b.hy))
        .then_with(|| geo_f64_cmp(a.lx, b.lx))
        .then_with(|| geo_f64_cmp(a.ly, b.ly))
        .then(Ordering::Equal)
}

/// Comparison key for circles. As with boxes, PG has no
/// circle_cmp: circle_lt/gt/eq/... compare circle_ar ONLY. This
/// key keeps area primary and breaks ties on center, then radius.
#[allow(dead_code)]
pub(crate) fn circle_cmp(a: &GeoCircle, b: &GeoCircle) -> std::cmp::Ordering {
    geo_f64_cmp(circle_area(a), circle_area(b))
        .then_with(|| geo_f64_cmp(a.cx, b.cx))
        .then_with(|| geo_f64_cmp(a.cy, b.cy))
        .then_with(|| geo_f64_cmp(a.r, b.r))
}

/// Comparison key for polygons. PG defines no polygon ordering
/// at all (only poly_same, the `~=` operator); this total-order
/// key is an extension: bounding-box area first (the GiST
/// boundbox PG stores with every polygon), then point count,
/// then the points lexicographically.
#[allow(dead_code)]
pub(crate) fn polygon_cmp(a: &[(f64, f64)], b: &[(f64, f64)]) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    let (ba, bb) = (polygon_bbox(a), polygon_bbox(b));
    let ord = geo_f64_cmp(box_area(&ba), box_area(&bb)).then_with(|| a.len().cmp(&b.len()));
    if ord != Ordering::Equal {
        return ord;
    }
    for (p, q) in a.iter().zip(b.iter()) {
        let ord = geo_f64_cmp(p.0, q.0).then_with(|| geo_f64_cmp(p.1, q.1));
        if ord != Ordering::Equal {
            return ord;
        }
    }
    Ordering::Equal
}

/// Scan a point-list surface form (lseg / path / polygon shapes)
/// into points: parenthesized pairs, bracketed lists, or the flat
/// number sequence. Separators are `()[]`, commas and whitespace;
/// every token must parse as a float8 (so `NaN` / `Infinity`
/// points work, and junk like `3asdf` fails). Bracket balance is
/// required, as in PG's decoders.
pub(crate) fn parse_point_list(s: &str) -> Option<Vec<(f64, f64)>> {
    if s.matches('(').count() != s.matches(')').count()
        || s.matches('[').count() != s.matches(']').count()
    {
        return None;
    }
    let mut nums: Vec<f64> = Vec::new();
    let mut cur = String::new();
    for c in s.chars() {
        if matches!(c, '(' | ')' | '[' | ']' | ',') || c.is_whitespace() {
            if !cur.is_empty() {
                nums.push(parse_f64(&cur)?);
                cur.clear();
            }
        } else {
            cur.push(c);
        }
    }
    if !cur.is_empty() {
        nums.push(parse_f64(&cur)?);
    }
    if nums.len() < 2 || nums.len() % 2 != 0 {
        return None;
    }
    Some(nums.chunks(2).map(|p| (p[0], p[1])).collect())
}

/// PG lseg_in surface forms: `[(x1,y1),(x2,y2)]`,
/// `(x1,y1),(x2,y2)`, or the flat `x1,y1,x2,y2`.
pub(crate) fn parse_lseg(s: &str) -> Option<((f64, f64), (f64, f64))> {
    let pts = parse_point_list(s)?;
    if pts.len() != 2 {
        return None;
    }
    Some((pts[0], pts[1]))
}

/// PG lseg_out: `[(x1,y1),(x2,y2)]`.
pub(crate) fn lseg_to_text(a: (f64, f64), b: (f64, f64)) -> String {
    format!("[{},{}]", point_to_text(a.0, a.1), point_to_text(b.0, b.1))
}

/// A parsed path: its points plus the open/closed flag (PG PATH).
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct GeoPath {
    pub pts: Vec<(f64, f64)>,
    pub closed: bool,
}

/// PG path_in: a leading `[` makes an OPEN path; every other
/// form (`((...))`, `(...)`, flat numbers) is CLOSED.
pub(crate) fn parse_path(s: &str) -> Option<GeoPath> {
    let closed = !s.trim_start().starts_with('[');
    let pts = parse_point_list(s)?;
    Some(GeoPath { pts, closed })
}

/// PG path_out: closed paths render `((x,y),...)`, open paths
/// `[(x,y),...]` (path_encode PATH_CLOSED / PATH_OPEN).
pub(crate) fn path_to_text(pts: &[(f64, f64)], closed: bool) -> String {
    let inner: Vec<String> = pts.iter().map(|(x, y)| point_to_text(*x, *y)).collect();
    if closed {
        format!("({})", inner.join(","))
    } else {
        format!("[{}]", inner.join(","))
    }
}

/// PG19 point-in-polygon (geo_ops.c point_inside / poly_contain_pt):
/// ray casting with PG's exact on-boundary convention (a point on
/// an edge counts as inside via the lseg on-point tests).
pub(crate) fn point_in_polygon(pt: (f64, f64), poly: &[(f64, f64)]) -> bool {
    // Even-odd ray cast to +infinity in x, PG poly_contain_pt style.
    let (px, py) = pt;
    let n = poly.len();
    if n < 3 {
        return false;
    }
    let mut inside = false;
    for i in 0..n {
        let (x1, y1) = poly[i];
        let (x2, y2) = poly[(i + 1) % n];
        // On-segment (collinear and within the edge's bbox) is IN.
        let cross = (px - x1) * (y2 - y1) - (py - y1) * (x2 - x1);
        if cross == 0.0
            && px >= x1.min(x2)
            && px <= x1.max(x2)
            && py >= y1.min(y2)
            && py <= y1.max(y2)
        {
            return true;
        }
        if (y1 > py) != (y2 > py) {
            let xint = x1 + (py - y1) * (x2 - x1) / (y2 - y1);
            if px < xint {
                inside = !inside;
            } else if px == xint {
                return true;
            }
        }
    }
    inside
}

/// v2.58: canonical text forms for lseg / path, built on the
/// `parse_lseg` / `parse_path` / `path_to_text` helpers above.
pub(crate) fn canonical_lseg(s: &str) -> Option<String> {
    let (p1, p2) = parse_lseg(s)?;
    Some(lseg_to_text(p1, p2))
}

pub(crate) fn canonical_path(s: &str) -> Option<String> {
    let p = parse_path(s)?;
    Some(path_to_text(&p.pts, p.closed))
}

/// A line as (A, B, C) for `Ax + By + C = 0`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct GeoLine {
    pub a: f64,
    pub b: f64,
    pub c: f64,
}

/// PG line_in (geo_ops.c): `{A,B,C}` stored as-is (A and B not both
/// zero), or two distinct points, which PG routes through
/// line_construct(point, lseg_sl): slope m = (y1-y2)/(x1-x2)
/// (infinite when x1 == x2, zero when y1 == y2), then vertical
/// lines are `{-1,0,x1}`, horizontal `{0,-1,y1}`, and the general
/// case `{m,-1, y1 - m*x1}` (with -0 C normalized to 0).
pub(crate) fn parse_line(s: &str) -> Option<GeoLine> {
    let t = s.trim();
    if let Some(inner) = t.strip_prefix('{').and_then(|r| r.strip_suffix('}')) {
        let parts: Vec<&str> = inner.split(',').collect();
        if parts.len() != 3 {
            return None;
        }
        let a = parse_f64(parts[0])?;
        let b = parse_f64(parts[1])?;
        let c = parse_f64(parts[2])?;
        if a == 0.0 && b == 0.0 {
            return None;
        }
        return Some(GeoLine { a, b, c });
    }
    let pts = parse_point_list(s)?;
    if pts.len() != 2 || pts[0] == pts[1] {
        return None;
    }
    let (x1, y1) = pts[0];
    let (x2, y2) = pts[1];
    if x1 == x2 {
        // Vertical: slope is infinite.
        Some(GeoLine {
            a: -1.0,
            b: 0.0,
            c: x1,
        })
    } else if y1 == y2 {
        // Horizontal: slope is zero.
        Some(GeoLine {
            a: 0.0,
            b: -1.0,
            c: y1,
        })
    } else {
        let m = (y1 - y2) / (x1 - x2);
        let mut c = y1 - m * x1;
        if c == 0.0 {
            c = 0.0; // PG: avoid -0
        }
        Some(GeoLine { a: m, b: -1.0, c })
    }
}

pub(crate) fn line_to_text(l: &GeoLine) -> String {
    format!("{{{},{},{}}}", geo_f64(l.a), geo_f64(l.b), geo_f64(l.c))
}

pub(crate) fn canonical_line(s: &str) -> Option<String> {
    Some(line_to_text(&parse_line(s)?))
}

/// v2.58 geo types have no dedicated `Value` variant (unlike
/// `Numeric`): every row's stored text and every literal `::lseg`/
/// `::line`/etc. cast runs through `geo_input` to validate + canonicalize
/// it. A `WHERE`/`ORDER BY` expression with a geometry literal operand
/// (the common case: comparing/measuring against a fixed reference
/// shape) re-runs this parse-then-reformat on that *same* literal text
/// once per row, since the tree-walking evaluator has no constant
/// folding. `geo_input` is a pure function of `(ty, s)`, so a
/// thread-local cache keyed on that pair -- same pattern as
/// `regex::compile_opts`'s `REGEX_CACHE` -- turns the repeat calls into
/// a clone of the first call's result. Bounded like the regex cache
/// (32 entries): only successful canonicalizations are cached, so an
/// invalid literal still re-reports the same error on every call.
const GEO_INPUT_CACHE_CAP: usize = 32;

thread_local! {
    static GEO_INPUT_CACHE: std::cell::RefCell<std::collections::HashMap<(u8, String), String>> =
        std::cell::RefCell::new(std::collections::HashMap::new());
}

fn geo_cache_tag(ty: ColType) -> Option<u8> {
    Some(match ty {
        ColType::Point => 0,
        ColType::BoxGeo => 1,
        ColType::Circle => 2,
        ColType::Polygon => 3,
        ColType::Lseg => 4,
        ColType::PathGeo => 5,
        ColType::Line => 6,
        _ => return None,
    })
}

pub(crate) fn geo_input(ty: ColType, s: &str) -> Result<String, ExecError> {
    let tag = geo_cache_tag(ty);
    let cache_key = tag.map(|t| (t, s.to_string()));
    if let Some(key) = &cache_key
        && let Some(hit) = GEO_INPUT_CACHE.with(|c| c.borrow().get(key).cloned())
    {
        return Ok(hit);
    }
    // PG19 float8in: a numeric token that overflows float8 is
    // 22003 ("<tok>" is out of range for type double precision),
    // distinct from a syntax error; literal infinity is accepted.
    for tok in s.split(|c: char| !(c.is_ascii_alphanumeric() || c == '.' || c == '+' || c == '-')) {
        if tok.is_empty() {
            continue;
        }
        if let Ok(v) = tok.parse::<f64>() {
            let lt = tok.to_ascii_lowercase();
            if v.is_infinite()
                && !matches!(
                    lt.as_str(),
                    "inf" | "infinity" | "+inf" | "-inf" | "+infinity" | "-infinity"
                )
            {
                return Err(exec_err(
                    "22003",
                    format!("\"{}\" is out of range for type double precision", tok),
                ));
            }
        }
    }
    let (name, canon) = match ty {
        ColType::Point => ("point", canonical_point(s)),
        ColType::BoxGeo => ("box", canonical_box(s)),
        ColType::Circle => ("circle", canonical_circle(s)),
        ColType::Polygon => ("polygon", canonical_polygon(s)),
        ColType::Lseg => ("lseg", canonical_lseg(s)),
        ColType::PathGeo => ("path", canonical_path(s)),
        ColType::Line => ("line", canonical_line(s)),
        _ => return Ok(s.to_string()),
    };
    let canon = canon.ok_or_else(|| {
        exec_err(
            "22P02",
            format!("invalid input syntax for type {}: \"{}\"", name, s),
        )
    })?;
    if let Some(key) = cache_key {
        GEO_INPUT_CACHE.with(|c| {
            let mut c = c.borrow_mut();
            if c.len() >= GEO_INPUT_CACHE_CAP {
                c.clear();
            }
            c.insert(key, canon.clone());
        });
    }
    Ok(canon)
}

fn f64_arg(v: &Value) -> Option<f64> {
    match v {
        Value::Float(f) => Some(*f),
        Value::Float4(f) => Some(*f as f64),
        Value::Int(i) | Value::BigInt(i) => Some(*i as f64),
        Value::SmallInt(i) => Some(*i as f64),
        Value::Numeric(n) => Some(n.to_f64()),
        _ => None,
    }
}

/// v2.44: geometric builtins on evaluated values (PG19 geo_ops.c):
/// circle_center(circle), center(box|circle), point(float8, float8),
/// box(point, point). Returns None for non-geometric names.
pub(crate) fn try_eval_geo_func(name: &str, vals: &[Value]) -> Option<Result<Value, ExecError>> {
    let text_of = |v: &Value| -> Option<String> {
        match v {
            Value::Text(s) | Value::BpChar(s) => Some(s.to_string()),
            _ => None,
        }
    };
    match name {
        "circle_center" if vals.len() == 1 => {
            if matches!(vals[0], Value::Null) {
                return Some(Ok(Value::Null));
            }
            let s = text_of(&vals[0])?;
            Some(match parse_circle(&s) {
                Some(c) => Ok(Value::text(point_to_text(c.cx, c.cy))),
                None => Err(geo_input(ColType::Circle, &s).unwrap_err()),
            })
        }
        "center" if vals.len() == 1 => {
            if matches!(vals[0], Value::Null) {
                return Some(Ok(Value::Null));
            }
            let s = text_of(&vals[0])?;
            // v2.58: center(lseg) is the segment midpoint, and
            // center(polygon) is poly_center (vertex average — see
            // polygon_center). Closed paths share the polygon
            // surface form and get the same treatment. PG has no
            // center(path) / center(lseg) catalog entries (those
            // centers are spelled point(lseg) / point(box)), but
            // the task calls for center() to cover them.
            let t = s.trim_start();
            if t.starts_with('[') {
                if let Some((a, b)) = parse_lseg(&s) {
                    let m = point_add(a, b);
                    return Some(Ok(Value::text(point_to_text(m.0 / 2.0, m.1 / 2.0))));
                }
            }
            if t.starts_with("((") {
                if let Some(pts) = parse_polygon(&s) {
                    let c = polygon_center(&pts);
                    return Some(Ok(Value::text(point_to_text(c.0, c.1))));
                }
            }
            if let Some(c) = parse_circle(&s) {
                return Some(Ok(Value::text(point_to_text(c.cx, c.cy))));
            }
            Some(match parse_box(&s) {
                Some(b) => Ok(Value::text(point_to_text(
                    (b.hx + b.lx) / 2.0,
                    (b.hy + b.ly) / 2.0,
                ))),
                None => Err(geo_input(ColType::BoxGeo, &s).unwrap_err()),
            })
        }
        "point" if vals.len() == 2 => {
            if vals.iter().any(|v| matches!(v, Value::Null)) {
                return Some(Ok(Value::Null));
            }
            let x = f64_arg(&vals[0])?;
            let y = f64_arg(&vals[1])?;
            Some(Ok(Value::text(point_to_text(x, y))))
        }
        // v2.58: PG's point(x) conversions (pg_proc: point(circle)
        // is circle_center, point(lseg) is lseg_center, point(box)
        // is box_center, point(polygon) is poly_center).
        "point" if vals.len() == 1 => {
            if matches!(vals[0], Value::Null) {
                return Some(Ok(Value::Null));
            }
            let s = text_of(&vals[0])?;
            let t = s.trim_start();
            if t.starts_with('[') {
                let (a, b) = parse_lseg(&s)?;
                let m = point_add(a, b);
                return Some(Ok(Value::text(point_to_text(m.0 / 2.0, m.1 / 2.0))));
            }
            if t.starts_with("((") {
                if let Some(pts) = parse_polygon(&s) {
                    let c = polygon_center(&pts);
                    return Some(Ok(Value::text(point_to_text(c.0, c.1))));
                }
            }
            if let Some(c) = parse_circle(&s) {
                // A two-point non-circle reading is a box; the
                // circle reading of "(x,y),(..)" fails in
                // parse_circle, so only genuine circle/point text
                // lands here. Box text is handled below.
                if !t.contains("),(") {
                    return Some(Ok(Value::text(point_to_text(c.cx, c.cy))));
                }
            }
            Some(match parse_box(&s) {
                Some(b) => {
                    let c = box_center(&b);
                    Ok(Value::text(point_to_text(c.0, c.1)))
                }
                None => Err(geo_input(ColType::BoxGeo, &s).unwrap_err()),
            })
        }
        // v2.58: poly_center(polygon) (geo_ops.c poly_center ->
        // poly_to_circle center: the vertex average).
        "poly_center" if vals.len() == 1 => {
            if matches!(vals[0], Value::Null) {
                return Some(Ok(Value::Null));
            }
            let s = text_of(&vals[0])?;
            Some(match parse_polygon(&s) {
                Some(pts) => {
                    let c = polygon_center(&pts);
                    Ok(Value::text(point_to_text(c.0, c.1)))
                }
                None => Err(geo_input(ColType::Polygon, &s).unwrap_err()),
            })
        }
        "box" if vals.len() == 2 => {
            if vals.iter().any(|v| matches!(v, Value::Null)) {
                return Some(Ok(Value::Null));
            }
            let a = parse_point(&text_of(&vals[0])?)?;
            let b = parse_point(&text_of(&vals[1])?)?;
            let bx = GeoBox {
                hx: a.0.max(b.0),
                hy: a.1.max(b.1),
                lx: a.0.min(b.0),
                ly: a.1.min(b.1),
            };
            Some(Ok(Value::text(box_to_text(&bx))))
        }
        // v2.49: PG19 polygon(box) (geo_ops.c box_poly): the four
        // corners in (low,low)-(low,high)-(high,high)-(high,low)
        // order. Also polygon(polygon) identity via re-canonicalize.
        // v2.58: polygon(npts, circle) — PG circle_poly.
        "polygon" if vals.len() == 2 => {
            if vals.iter().any(|v| matches!(v, Value::Null)) {
                return Some(Ok(Value::Null));
            }
            let n = f64_arg(&vals[0])? as i64;
            let s = text_of(&vals[1])?;
            let c = parse_circle(&s)?;
            if c.r == 0.0 {
                return Some(Err(exec_err(
                    "0A000",
                    "cannot convert circle with radius zero to polygon".to_string(),
                )));
            }
            if n < 2 {
                return Some(Err(exec_err(
                    "22023",
                    "must request at least 2 points".to_string(),
                )));
            }
            let pts: Vec<(f64, f64)> = (0..n)
                .map(|i| {
                    let a = 2.0 * std::f64::consts::PI * (i as f64) / (n as f64);
                    (c.cx - c.r * a.cos(), c.cy + c.r * a.sin())
                })
                .collect();
            Some(Ok(Value::text(polygon_to_text(&pts))))
        }
        "polygon" if vals.len() == 1 => {
            if matches!(vals[0], Value::Null) {
                return Some(Ok(Value::Null));
            }
            let s = text_of(&vals[0])?;
            // v2.58: polygon(path) (geo_ops.c path_poly): an OPEN
            // path is error 22023 "open path cannot be converted
            // to polygon"; a closed path converts point-for-point
            // (the closed-path and polygon text forms coincide).
            if s.trim_start().starts_with('[') {
                return Some(match parse_path(&s) {
                    Some(p) if !p.closed => Err(exec_err(
                        "22023",
                        "open path cannot be converted to polygon".to_string(),
                    )),
                    Some(p) => Ok(Value::text(polygon_to_text(&p.pts))),
                    None => Err(geo_input(ColType::Polygon, &s).unwrap_err()),
                });
            }
            // Box reading only for the two-pair box surface shape;
            // a flat/nested polygon literal reads as a polygon.
            let box_shaped =
                s.matches("),(").count() == 1 && s.starts_with('(') && s.ends_with(')');
            if box_shaped {
                if let Some(b) = parse_box(&s) {
                    let pts = vec![(b.lx, b.ly), (b.lx, b.hy), (b.hx, b.hy), (b.hx, b.ly)];
                    return Some(Ok(Value::text(polygon_to_text(&pts))));
                }
            }
            // v2.58: polygon(circle) — PG circle_to_poly: 12-gon,
            // x = cx - r*cos(a), y = cy + r*sin(a), a = 2*pi*i/12.
            if s.trim_start().starts_with('<') {
                if let Some(c) = parse_circle(&s) {
                    if c.r == 0.0 {
                        return Some(Err(exec_err(
                            "0A000",
                            "cannot convert circle with radius zero to polygon".to_string(),
                        )));
                    }
                    let pts: Vec<(f64, f64)> = (0..12)
                        .map(|i| {
                            let a = 2.0 * std::f64::consts::PI * (i as f64) / 12.0;
                            (c.cx - c.r * a.cos(), c.cy + c.r * a.sin())
                        })
                        .collect();
                    return Some(Ok(Value::text(polygon_to_text(&pts))));
                }
            }
            Some(match canonical_polygon(&s) {
                Some(c) => Ok(Value::text(c)),
                None => Err(geo_input(ColType::Polygon, &s).unwrap_err()),
            })
        }
        // v2.49: PG19 circle(box) (geo_ops.c box_circle): center is
        // the box center, radius the center-to-corner distance.
        // (The 1-arg circle form previously fed box text to the
        // circle input parser and raised 22P02.)
        "circle" if vals.len() == 1 => {
            if matches!(vals[0], Value::Null) {
                return Some(Ok(Value::Null));
            }
            let s = text_of(&vals[0])?;
            let box_shaped =
                s.matches("),(").count() == 1 && s.starts_with('(') && s.ends_with(')');
            if box_shaped {
                if let Some(b) = parse_box(&s) {
                    let cx = (b.hx + b.lx) / 2.0;
                    let cy = (b.hy + b.ly) / 2.0;
                    let r = ((b.hx - cx).powi(2) + (b.hy - cy).powi(2)).sqrt();
                    return Some(Ok(Value::text(circle_to_text(&GeoCircle { cx, cy, r }))));
                }
            }
            // v2.58: circle(polygon) (geo_ops.c poly_circle via
            // poly_to_circle): center is the vertex average,
            // radius the average center-to-vertex distance.
            if s.trim_start().starts_with("((") {
                if let Some(pts) = parse_polygon(&s) {
                    let c = polygon_center(&pts);
                    let r = polygon_avg_radius(&pts);
                    return Some(Ok(Value::text(circle_to_text(&GeoCircle {
                        cx: c.0,
                        cy: c.1,
                        r,
                    }))));
                }
            }
            Some(match canonical_circle(&s) {
                Some(c) => Ok(Value::text(c)),
                None => Err(geo_input(ColType::Circle, &s).unwrap_err()),
            })
        }
        // PG19 circle(point, float8) constructor (geo_ops.c
        // circle_construct): a negative radius is 22023.
        "circle" if vals.len() == 2 => {
            if vals.iter().any(|v| matches!(v, Value::Null)) {
                return Some(Ok(Value::Null));
            }
            let p = parse_point(&text_of(&vals[0])?)?;
            let r = f64_arg(&vals[1])?;
            if r < 0.0 {
                return Some(Err(exec_err(
                    "22023",
                    "circle radius must not be negative".to_string(),
                )));
            }
            Some(Ok(Value::text(circle_to_text(&GeoCircle {
                cx: p.0,
                cy: p.1,
                r,
            }))))
        }
        // v2.58: line(point, point) constructor (line_construct via
        // two points; identical points are 22023 in PG).
        "line" if vals.len() == 2 => {
            if vals.iter().any(|v| matches!(v, Value::Null)) {
                return Some(Ok(Value::Null));
            }
            let a = parse_point(&text_of(&vals[0])?)?;
            let b = parse_point(&text_of(&vals[1])?)?;
            if fp_eq(a.0, b.0) && fp_eq(a.1, b.1) {
                return Some(Err(exec_err(
                    "22023",
                    "invalid line specification: line has infinite slope".to_string(),
                )));
            }
            let l = if fp_eq(a.0, b.0) {
                GeoLine {
                    a: -1.0,
                    b: 0.0,
                    c: a.0,
                }
            } else if fp_eq(a.1, b.1) {
                GeoLine {
                    a: 0.0,
                    b: -1.0,
                    c: a.1,
                }
            } else {
                let m = (a.1 - b.1) / (a.0 - b.0);
                GeoLine {
                    a: m,
                    b: -1.0,
                    c: a.1 - m * a.0,
                }
            };
            Some(Ok(Value::text(line_to_text(&l))))
        }
        // v2.58: bound_box(box, box) — smallest box enclosing both.
        "bound_box" if vals.len() == 2 => {
            if vals.iter().any(|v| matches!(v, Value::Null)) {
                return Some(Ok(Value::Null));
            }
            let x = parse_box(&text_of(&vals[0])?)?;
            let y = parse_box(&text_of(&vals[1])?)?;
            let nb = GeoBox {
                hx: x.hx.max(y.hx),
                hy: x.hy.max(y.hy),
                lx: x.lx.min(y.lx),
                ly: x.ly.min(y.ly),
            };
            Some(Ok(Value::text(box_to_text(&nb))))
        }
        // v2.58: diagonal(box) — lseg from low to high corner.
        "diagonal" if vals.len() == 1 => {
            if matches!(vals[0], Value::Null) {
                return Some(Ok(Value::Null));
            }
            let bx = parse_box(&text_of(&vals[0])?)?;
            Some(Ok(Value::text(lseg_to_text(
                (bx.lx, bx.ly),
                (bx.hx, bx.hy),
            ))))
        }
        // ---- v2.58: scalar geometry builtins (geo_ops.c) ----
        // area(box) = box_area, area(circle) = circle_area,
        // area(path) = path_area (NULL for an open path),
        // area(polygon) = the same shoelace over the ring.
        "area" if vals.len() == 1 => {
            if matches!(vals[0], Value::Null) {
                return Some(Ok(Value::Null));
            }
            let s = text_of(&vals[0])?;
            let t = s.trim_start();
            if t.starts_with('<') {
                return Some(match parse_circle(&s) {
                    Some(c) => Ok(Value::Float(circle_area(&c))),
                    None => Err(geo_input(ColType::Circle, &s).unwrap_err()),
                });
            }
            if t.starts_with('[') {
                // An open path has no area in PG (path_area
                // returns NULL when !closed).
                return Some(match parse_path(&s) {
                    Some(_) => Ok(Value::Null),
                    None => Err(geo_input(ColType::Polygon, &s).unwrap_err()),
                });
            }
            if t.starts_with("((") {
                return Some(match parse_polygon(&s) {
                    Some(pts) => Ok(Value::Float(polygon_area(&pts))),
                    None => Err(geo_input(ColType::Polygon, &s).unwrap_err()),
                });
            }
            if let Some(b) = parse_box(&s) {
                return Some(Ok(Value::Float(box_area(&b))));
            }
            Some(match parse_circle(&s) {
                Some(c) => Ok(Value::Float(circle_area(&c))),
                None => Err(geo_input(ColType::BoxGeo, &s).unwrap_err()),
            })
        }
        "radius" if vals.len() == 1 => {
            if matches!(vals[0], Value::Null) {
                return Some(Ok(Value::Null));
            }
            let s = text_of(&vals[0])?;
            Some(match parse_circle(&s) {
                Some(c) => Ok(Value::Float(c.r)),
                None => Err(geo_input(ColType::Circle, &s).unwrap_err()),
            })
        }
        "diameter" if vals.len() == 1 => {
            if matches!(vals[0], Value::Null) {
                return Some(Ok(Value::Null));
            }
            let s = text_of(&vals[0])?;
            Some(match parse_circle(&s) {
                // geo_ops.c circle_diameter: radius * 2.
                Some(c) => Ok(Value::Float(c.r * 2.0)),
                None => Err(geo_input(ColType::Circle, &s).unwrap_err()),
            })
        }
        "width" if vals.len() == 1 => {
            if matches!(vals[0], Value::Null) {
                return Some(Ok(Value::Null));
            }
            let s = text_of(&vals[0])?;
            Some(match parse_box(&s) {
                Some(b) => Ok(Value::Float(box_width(&b))),
                None => Err(geo_input(ColType::BoxGeo, &s).unwrap_err()),
            })
        }
        "height" if vals.len() == 1 => {
            if matches!(vals[0], Value::Null) {
                return Some(Ok(Value::Null));
            }
            let s = text_of(&vals[0])?;
            Some(match parse_box(&s) {
                Some(b) => Ok(Value::Float(box_height(&b))),
                None => Err(geo_input(ColType::BoxGeo, &s).unwrap_err()),
            })
        }
        // ishorizontal / isvertical: the (point, point) forms are
        // point_horiz / point_vert; the 1-arg forms take an lseg
        // (lseg_horizontal / lseg_vertical on its endpoints).
        "ishorizontal" | "isvertical" if vals.len() == 2 => {
            if vals.iter().any(|v| matches!(v, Value::Null)) {
                return Some(Ok(Value::Null));
            }
            let a = parse_point(&text_of(&vals[0])?)?;
            let b = parse_point(&text_of(&vals[1])?)?;
            Some(Ok(Value::Bool(if name == "ishorizontal" {
                point_horiz(a, b)
            } else {
                point_vert(a, b)
            })))
        }
        "ishorizontal" | "isvertical" if vals.len() == 1 => {
            if matches!(vals[0], Value::Null) {
                return Some(Ok(Value::Null));
            }
            let s = text_of(&vals[0])?;
            let (a, b) = parse_lseg(&s)?;
            Some(Ok(Value::Bool(if name == "ishorizontal" {
                point_horiz(a, b)
            } else {
                point_vert(a, b)
            })))
        }
        // slope(point, point): point_slope — +Infinity for a
        // vertical pair, never NULL (see point_slope).
        "slope" if vals.len() == 2 => {
            if vals.iter().any(|v| matches!(v, Value::Null)) {
                return Some(Ok(Value::Null));
            }
            let a = parse_point(&text_of(&vals[0])?)?;
            let b = parse_point(&text_of(&vals[1])?)?;
            Some(Ok(Value::Float(point_slope(a, b))))
        }
        // npoints(path) = path_npoints, npoints(polygon) =
        // poly_npoints. p_npoints is not a PG19 catalog function;
        // it is accepted as an alias per the task spec.
        "npoints" | "p_npoints" | "path_npoints" | "poly_npoints" if vals.len() == 1 => {
            if matches!(vals[0], Value::Null) {
                return Some(Ok(Value::Null));
            }
            let s = text_of(&vals[0])?;
            Some(match parse_point_list(&s) {
                Some(pts) => Ok(Value::Int(pts.len() as i64)),
                None => Err(geo_input(ColType::Polygon, &s).unwrap_err()),
            })
        }
        "isclosed" | "isopen" if vals.len() == 1 => {
            if matches!(vals[0], Value::Null) {
                return Some(Ok(Value::Null));
            }
            let s = text_of(&vals[0])?;
            Some(match parse_path(&s) {
                Some(p) => Ok(Value::Bool(if name == "isclosed" {
                    p.closed
                } else {
                    !p.closed
                })),
                None => Err(geo_input(ColType::Polygon, &s).unwrap_err()),
            })
        }
        // pclose(path) / popen(path): path_close / path_open —
        // same points, the closed flag (and text form) flipped.
        "pclose" | "popen" if vals.len() == 1 => {
            if matches!(vals[0], Value::Null) {
                return Some(Ok(Value::Null));
            }
            let s = text_of(&vals[0])?;
            Some(match parse_path(&s) {
                Some(p) => Ok(Value::text(path_to_text(&p.pts, name == "pclose"))),
                None => Err(geo_input(ColType::Polygon, &s).unwrap_err()),
            })
        }
        // lseg(point, point): lseg_construct. lseg(box) is
        // box_diagonal: the (high, low) positive-slope diagonal.
        "lseg" if vals.len() == 2 => {
            if vals.iter().any(|v| matches!(v, Value::Null)) {
                return Some(Ok(Value::Null));
            }
            let a = parse_point(&text_of(&vals[0])?)?;
            let b = parse_point(&text_of(&vals[1])?)?;
            Some(Ok(Value::text(lseg_to_text(a, b))))
        }
        "lseg" if vals.len() == 1 => {
            if matches!(vals[0], Value::Null) {
                return Some(Ok(Value::Null));
            }
            let s = text_of(&vals[0])?;
            Some(match parse_box(&s) {
                Some(b) => Ok(Value::text(lseg_to_text((b.hx, b.hy), (b.lx, b.ly)))),
                None => Err(geo_input(ColType::BoxGeo, &s).unwrap_err()),
            })
        }
        // path(polygon): poly_path — the polygon's points as a
        // CLOSED path (the text forms coincide).
        "path" if vals.len() == 1 => {
            if matches!(vals[0], Value::Null) {
                return Some(Ok(Value::Null));
            }
            let s = text_of(&vals[0])?;
            Some(match parse_polygon(&s) {
                Some(pts) => Ok(Value::text(path_to_text(&pts, true))),
                None => Err(geo_input(ColType::Polygon, &s).unwrap_err()),
            })
        }
        _ => None,
    }
}

/// v2.49: the geometric containment/overlap operators behind the
/// JsonOp expression node (`<@`, `@>`, `&&`), dispatched on the
/// operands' STATIC types (values are canonical text for every geo
/// type, so value-level dispatch cannot see them). `lt`/`rt` are
/// PG type names; either may be None for an untyped literal, in
/// which case the pair table infers it from the known side.
/// Returns None when the (type, op, type) triple is not geometric.
pub(crate) fn eval_geo_containment(
    op: crate::sql::JsonOp,
    lt: Option<&str>,
    rt: Option<&str>,
    a: &Value,
    b: &Value,
) -> Option<Result<Value, ExecError>> {
    use crate::sql::JsonOp;
    let text_of = |v: &Value| -> Option<String> {
        match v {
            Value::Text(s) | Value::BpChar(s) => Some(s.to_string()),
            _ => None,
        }
    };
    if matches!(a, Value::Null) || matches!(b, Value::Null) {
        // PG: any NULL operand makes the operator NULL — but only
        // claim the triple if it is geometric at all.
        let geo = matches!(lt, Some("point" | "box" | "circle" | "polygon"))
            || matches!(rt, Some("point" | "box" | "circle" | "polygon"));
        return if geo { Some(Ok(Value::Null)) } else { None };
    }
    let (ta, tb) = (text_of(a)?, text_of(b)?);
    let lt_s: Option<String> = lt
        .map(|s| s.to_string())
        .or_else(|| infer_geo(&ta).map(|s| s.to_string()));
    let rt_s: Option<String> = rt
        .map(|s| s.to_string())
        .or_else(|| infer_geo(&tb).map(|s| s.to_string()));
    let lt: Option<&str> = lt_s.as_deref();
    let rt: Option<&str> = rt_s.as_deref();
    let bool_of = |x: bool| Some(Ok(Value::Bool(x)));
    match (lt, op, rt) {
        (Some("point"), JsonOp::ContainedBy, Some("box")) => {
            let p = parse_point(&ta)?;
            let bx = parse_box(&tb)?;
            bool_of(p.0 >= bx.lx && p.0 <= bx.hx && p.1 >= bx.ly && p.1 <= bx.hy)
        }
        (Some("box"), JsonOp::Contains, Some("point")) => {
            let bx = parse_box(&ta)?;
            let p = parse_point(&tb)?;
            bool_of(p.0 >= bx.lx && p.0 <= bx.hx && p.1 >= bx.ly && p.1 <= bx.hy)
        }
        (Some("point"), JsonOp::ContainedBy, Some("circle")) => {
            let p = parse_point(&ta)?;
            let c = parse_circle(&tb)?;
            bool_of((p.0 - c.cx).powi(2) + (p.1 - c.cy).powi(2) <= c.r * c.r)
        }
        (Some("circle"), JsonOp::Contains, Some("point")) => {
            let c = parse_circle(&ta)?;
            let p = parse_point(&tb)?;
            bool_of((p.0 - c.cx).powi(2) + (p.1 - c.cy).powi(2) <= c.r * c.r)
        }
        (Some("point"), JsonOp::ContainedBy, Some("polygon")) => {
            let p = parse_point(&ta)?;
            let poly = parse_polygon(&tb)?;
            bool_of(point_in_polygon(p, &poly))
        }
        (Some("polygon"), JsonOp::Contains, Some("point")) => {
            let poly = parse_polygon(&ta)?;
            let p = parse_point(&tb)?;
            bool_of(point_in_polygon(p, &poly))
        }
        (Some("point"), JsonOp::ContainedBy, None) => {
            // Untyped right literal against a point: try box, then
            // circle, then polygon (the shapes are mutually
            // exclusive enough for the suite's forms).
            let p = parse_point(&ta)?;
            if let Some(bx) = parse_box(&tb) {
                bool_of(p.0 >= bx.lx && p.0 <= bx.hx && p.1 >= bx.ly && p.1 <= bx.hy)
            } else if let Some(c) = parse_circle(&tb) {
                bool_of((p.0 - c.cx).powi(2) + (p.1 - c.cy).powi(2) <= c.r * c.r)
            } else {
                let poly = parse_polygon(&tb)?;
                bool_of(point_in_polygon(p, &poly))
            }
        }
        (Some("box"), JsonOp::ContainedBy, Some("box")) => {
            bool_of(box_contained(&parse_box(&ta)?, &parse_box(&tb)?))
        }
        (Some("box"), JsonOp::Contains, Some("box")) => {
            bool_of(box_contained(&parse_box(&tb)?, &parse_box(&ta)?))
        }
        (Some("box"), JsonOp::Overlaps, Some("box")) => {
            bool_of(boxes_overlap(&parse_box(&ta)?, &parse_box(&tb)?))
        }
        (Some("circle"), JsonOp::Overlaps, Some("circle")) => {
            bool_of(circles_overlap(&parse_circle(&ta)?, &parse_circle(&tb)?))
        }
        (Some("polygon"), JsonOp::Overlaps, Some("polygon")) => bool_of(boxes_overlap(
            &polygon_bbox(&parse_polygon(&ta)?),
            &polygon_bbox(&parse_polygon(&tb)?),
        )),
        (Some("polygon"), JsonOp::ContainedBy, Some("polygon")) => {
            let x = parse_polygon(&ta)?;
            let y = parse_polygon(&tb)?;
            bool_of(x.iter().all(|p| point_in_polygon(*p, &y)))
        }
        (Some("polygon"), JsonOp::Contains, Some("polygon")) => {
            let x = parse_polygon(&ta)?;
            let y = parse_polygon(&tb)?;
            bool_of(y.iter().all(|p| point_in_polygon(*p, &x)))
        }
        // v2.58: point <@ lseg / line / path
        (Some("point"), JsonOp::ContainedBy, Some("lseg")) => {
            let p = parse_point(&ta)?;
            let s = parse_lseg(&tb)?;
            bool_of(point_on_lseg(p, s.0, s.1))
        }
        (Some("lseg"), JsonOp::Contains, Some("point")) => {
            let s = parse_lseg(&ta)?;
            let p = parse_point(&tb)?;
            bool_of(point_on_lseg(p, s.0, s.1))
        }
        (Some("point"), JsonOp::ContainedBy, Some("line")) => {
            let p = parse_point(&ta)?;
            let l = parse_line(&tb)?;
            bool_of(fp_eq(l.a * p.0 + l.b * p.1 + l.c, 0.0))
        }
        (Some("line"), JsonOp::Contains, Some("point")) => {
            let l = parse_line(&ta)?;
            let p = parse_point(&tb)?;
            bool_of(fp_eq(l.a * p.0 + l.b * p.1 + l.c, 0.0))
        }
        (Some("point"), JsonOp::ContainedBy, Some("path")) => {
            let p = parse_point(&ta)?;
            let pa = parse_path(&tb)?;
            if pa.closed {
                return bool_of(point_in_polygon(p, &pa.pts));
            }
            let n = pa.pts.len();
            let segs = if pa.closed && n > 1 {
                n
            } else {
                n.saturating_sub(1)
            };
            let mut hit = false;
            for i in 0..segs {
                hit = hit || point_on_lseg(p, pa.pts[i], pa.pts[(i + 1) % n]);
            }
            bool_of(hit)
        }
        (Some("circle"), JsonOp::ContainedBy, Some("circle")) => {
            let x = parse_circle(&ta)?;
            let y = parse_circle(&tb)?;
            bool_of((x.cx - y.cx).hypot(x.cy - y.cy) + x.r <= y.r)
        }
        (Some("circle"), JsonOp::Contains, Some("circle")) => {
            let x = parse_circle(&ta)?;
            let y = parse_circle(&tb)?;
            bool_of((x.cx - y.cx).hypot(x.cy - y.cy) + y.r <= x.r)
        }
        (Some("circle"), JsonOp::ContainedBy, Some("box")) => {
            let c = parse_circle(&ta)?;
            let bx = parse_box(&tb)?;
            bool_of(
                c.cx - c.r >= bx.lx
                    && c.cx + c.r <= bx.hx
                    && c.cy - c.r >= bx.ly
                    && c.cy + c.r <= bx.hy,
            )
        }
        (Some("box"), JsonOp::Contains, Some("circle")) => {
            let bx = parse_box(&ta)?;
            let c = parse_circle(&tb)?;
            bool_of(
                c.cx - c.r >= bx.lx
                    && c.cx + c.r <= bx.hx
                    && c.cy - c.r >= bx.ly
                    && c.cy + c.r <= bx.hy,
            )
        }
        // v2.58: &< / &> (overleft/overright) for box/circle/polygon pairs:
        // PG: a &< b iff a.high.x <= b.high.x; a &> b iff a.low.x >= b.low.x
        // (circle edges are center -/+ radius; polygon uses boundbox).
        (Some("box"), JsonOp::OverLeft, Some("box")) => {
            bool_of(parse_box(&ta)?.hx <= parse_box(&tb)?.hx)
        }
        (Some("box"), JsonOp::OverRight, Some("box")) => {
            bool_of(parse_box(&ta)?.lx >= parse_box(&tb)?.lx)
        }
        (Some("circle"), JsonOp::OverLeft, Some("circle")) => {
            let x = parse_circle(&ta)?;
            let y = parse_circle(&tb)?;
            bool_of(x.cx + x.r <= y.cx + y.r)
        }
        (Some("circle"), JsonOp::OverRight, Some("circle")) => {
            let x = parse_circle(&ta)?;
            let y = parse_circle(&tb)?;
            bool_of(x.cx - x.r >= y.cx - y.r)
        }
        (Some("polygon"), JsonOp::OverLeft, Some("polygon")) => {
            bool_of(polygon_bbox(&parse_polygon(&ta)?).hx <= polygon_bbox(&parse_polygon(&tb)?).hx)
        }
        (Some("polygon"), JsonOp::OverRight, Some("polygon")) => {
            bool_of(polygon_bbox(&parse_polygon(&ta)?).lx >= polygon_bbox(&parse_polygon(&tb)?).lx)
        }
        (Some("point"), JsonOp::OverLeft, Some("point")) => {
            bool_of(parse_point(&ta)?.0 <= parse_point(&tb)?.0)
        }
        (Some("point"), JsonOp::OverRight, Some("point")) => {
            bool_of(parse_point(&ta)?.0 >= parse_point(&tb)?.0)
        }
        _ => None,
    }
}

/// PG circle `&&` (circle_overlap): centers within r1 + r2.
pub(crate) fn circles_overlap(a: &GeoCircle, b: &GeoCircle) -> bool {
    let dx = a.cx - b.cx;
    let dy = a.cy - b.cy;
    (dx * dx + dy * dy).sqrt() <= a.r + b.r
}

/// PG box `&&` (box_overlap).
pub(crate) fn boxes_overlap(a: &GeoBox, b: &GeoBox) -> bool {
    a.lx <= b.hx && b.lx <= a.hx && a.ly <= b.hy && b.ly <= a.hy
}

/// PG box `<@` (box_contained): a entirely within b.
pub(crate) fn box_contained(a: &GeoBox, b: &GeoBox) -> bool {
    a.lx >= b.lx && a.hx <= b.hx && a.ly >= b.ly && a.hy <= b.hy
}

/// v2.44: `__point_subscript_assign(base, path, newval)` — PG19
/// subscripting for point treats it as a fixed-length float8[2]:
/// index 0 is x, 1 is y; any other index is 2202E. A NULL base is
/// a no-op (stays NULL); a NULL assigned value is ignored (the
/// base is returned unchanged); a NULL subscript is 22004.
pub(crate) fn eval_point_subscript_assign(vals: &[Value]) -> Result<Value, ExecError> {
    let (_, path) =
        match crate::exec::json::json_path_list_arg("__point_subscript_assign", &vals[1])? {
            None => return Ok(Value::Null),
            Some(p) => p,
        };
    if path.iter().any(|e| e.is_none()) {
        return Err(exec_err(
            "22004",
            "array subscript in assignment must not be null",
        ));
    }
    if matches!(vals[0], Value::Null) {
        return Ok(Value::Null);
    }
    let idx: i64 = path
        .first()
        .and_then(|s| s.as_ref())
        .and_then(|s| s.parse::<i64>().ok())
        .unwrap_or(-1);
    if path.len() != 1 || !(0..=1).contains(&idx) {
        return Err(exec_err("2202E", "array subscript out of range"));
    }
    if matches!(vals[2], Value::Null) {
        return Ok(vals[0].clone());
    }
    let base = match &vals[0] {
        Value::Text(s) | Value::BpChar(s) => s.clone(),
        _ => return Ok(vals[0].clone()),
    };
    let Some(mut pt) = parse_point(&base) else {
        return Ok(vals[0].clone());
    };
    let nv = match &vals[2] {
        Value::Float(f) => *f,
        Value::Float4(f) => *f as f64,
        Value::Int(i) | Value::BigInt(i) => *i as f64,
        Value::SmallInt(i) => *i as f64,
        Value::Numeric(n) => n.to_f64(),
        Value::Text(s) | Value::BpChar(s) => match s.parse::<f64>() {
            Ok(f) => f,
            Err(_) => return Ok(vals[0].clone()),
        },
        _ => return Ok(vals[0].clone()),
    };
    if idx == 0 {
        pt.0 = nv;
    } else {
        pt.1 = nv;
    }
    Ok(Value::text(point_to_text(pt.0, pt.1)))
}

// ---- v2.58 operator dispatch (integrator wiring) ----
fn txt(v: &Value) -> Option<String> {
    match v {
        Value::Text(s) | Value::BpChar(s) => Some(s.to_string()),
        _ => None,
    }
}
fn line_pts(l: &GeoLine) -> ((f64, f64), (f64, f64)) {
    // two points on A x + B y + C = 0
    if l.b.abs() > l.a.abs() {
        ((0.0, -l.c / l.b), (1.0, -(l.a + l.c) / l.b))
    } else {
        ((-l.c / l.a, 0.0), ((-(l.b + l.c) / l.a), 1.0))
    }
}
fn dist_pt_lineval(p: (f64, f64), l: &GeoLine) -> f64 {
    (l.a * p.0 + l.b * p.1 + l.c).abs() / (l.a * l.a + l.b * l.b).sqrt()
}
fn closest_pt_lineval(p: (f64, f64), l: &GeoLine) -> (f64, f64) {
    let d = l.a * l.a + l.b * l.b;
    let t = (l.a * p.0 + l.b * p.1 + l.c) / d;
    (p.0 - l.a * t, p.1 - l.b * t)
}
fn seg_intersect(a: (f64, f64), b: (f64, f64), c: (f64, f64), d: (f64, f64)) -> bool {
    let cr = |o: (f64, f64), p: (f64, f64), q: (f64, f64)| {
        (p.0 - o.0) * (q.1 - o.1) - (p.1 - o.1) * (q.0 - o.0)
    };
    let c1 = cr(a, b, c);
    let c2 = cr(a, b, d);
    let c3 = cr(c, d, a);
    let c4 = cr(c, d, b);
    (c1 * c2 < 0.0 && c3 * c4 < 0.0)
        || point_on_lseg(c, a, b)
        || point_on_lseg(d, a, b)
        || point_on_lseg(a, c, d)
        || point_on_lseg(b, c, d)
}
fn dist_seg_seg(a: (f64, f64), b: (f64, f64), c: (f64, f64), d: (f64, f64)) -> f64 {
    if seg_intersect(a, b, c, d) {
        return 0.0;
    }
    dist_point_lseg(a, c, d)
        .min(dist_point_lseg(b, c, d))
        .min(dist_point_lseg(c, a, b))
        .min(dist_point_lseg(d, a, b))
}
fn dist_pt_box(p: (f64, f64), bx: &GeoBox) -> f64 {
    let dx = if p.0 < bx.lx {
        bx.lx - p.0
    } else if p.0 > bx.hx {
        p.0 - bx.hx
    } else {
        0.0
    };
    let dy = if p.1 < bx.ly {
        bx.ly - p.1
    } else if p.1 > bx.hy {
        p.1 - bx.hy
    } else {
        0.0
    };
    (dx * dx + dy * dy).sqrt()
}
fn path_length(pts: &[(f64, f64)], closed: bool) -> f64 {
    let mut s = 0.0;
    for w in pts.windows(2) {
        s += dist_point_point(w[0], w[1]);
    }
    if closed && pts.len() > 1 {
        s += dist_point_point(*pts.last().unwrap(), pts[0]);
    }
    s
}
fn infer_geo(s: &str) -> Option<&'static str> {
    let t = s.trim();
    if t.starts_with('{') {
        return Some("line");
    }
    if t.starts_with('[') {
        return Some("lseg");
    }
    if t.starts_with('<') {
        return Some("circle");
    }
    if t.starts_with("((") {
        return Some("polygon");
    }
    if t.matches("),(").count() == 1 {
        return Some("box");
    }
    if t.starts_with('(') && t.ends_with(')') && t.matches(',').count() == 1 {
        return Some("point");
    }
    None
}
pub(crate) fn geo_type_of(
    lt: Option<&str>,
    rt: Option<&str>,
    a: &Value,
    b: &Value,
) -> (Option<String>, Option<String>) {
    let ta = txt(a);
    let tb = txt(b);
    let la = lt
        .map(|s| s.to_string())
        .or_else(|| ta.as_deref().and_then(infer_geo).map(|s| s.to_string()));
    let lb = rt
        .map(|s| s.to_string())
        .or_else(|| tb.as_deref().and_then(infer_geo).map(|s| s.to_string()));
    // borrow the known side for untyped literals in same-family ops handled by caller match on pairs; leave as-is
    (la, lb)
}
/// v2.58: binary geo operators arriving as UserOp (<->, ##, ?#, ?||, ?-|, ?-, ~=)
/// plus __tsquery_phrase-routed <->. Returns None if not a geo pair.
pub(crate) fn eval_geo_user_op(
    op: &str,
    lt: Option<&str>,
    rt: Option<&str>,
    a: &Value,
    b: &Value,
) -> Option<Result<Value, ExecError>> {
    if matches!(a, Value::Null) || matches!(b, Value::Null) {
        let geo = lt.is_some() || rt.is_some();
        return if geo { Some(Ok(Value::Null)) } else { None };
    }
    let (ta, tb) = (txt(a)?, txt(b)?);
    let (la, lb) = geo_type_of(lt, rt, a, b);
    let (la, lb) = (la.as_deref(), lb.as_deref());
    // Fill unknown side from known side for literal operands of same-shape families
    let pair = match (la, lb) {
        (Some(x), Some(y)) => (x, y),
        (Some(x), None) => (x, x),
        (None, Some(y)) => (y, y),
        (None, None) => return None,
    };
    let bf = |x: bool| Some(Ok(Value::Bool(x)));
    let ff = |x: f64| Some(Ok(Value::Float(x)));
    let pf = |p: (f64, f64)| Some(Ok(Value::text(point_to_text(p.0, p.1))));
    match (op, pair) {
        ("<->", ("point", "point")) => ff(dist_point_point(parse_point(&ta)?, parse_point(&tb)?)),
        ("<->", ("point", "lseg")) | ("<->", ("lseg", "point")) => {
            let (p, s) = if pair.0 == "point" {
                (parse_point(&ta)?, parse_lseg(&tb)?)
            } else {
                (parse_point(&tb)?, parse_lseg(&ta)?)
            };
            ff(dist_point_lseg(p, s.0, s.1))
        }
        ("<->", ("point", "line")) | ("<->", ("line", "point")) => {
            let (p, l) = if pair.0 == "point" {
                (parse_point(&ta)?, parse_line(&tb)?)
            } else {
                (parse_point(&tb)?, parse_line(&ta)?)
            };
            ff(dist_pt_lineval(p, &l))
        }
        ("<->", ("point", "box")) | ("<->", ("box", "point")) => {
            let (p, bx) = if pair.0 == "point" {
                (parse_point(&ta)?, parse_box(&tb)?)
            } else {
                (parse_point(&tb)?, parse_box(&ta)?)
            };
            ff(dist_pt_box(p, &bx))
        }
        ("<->", ("point", "path")) | ("<->", ("path", "point")) => {
            let (p, pa) = if pair.0 == "point" {
                (parse_point(&ta)?, parse_path(&tb)?)
            } else {
                (parse_point(&tb)?, parse_path(&ta)?)
            };
            let mut d = f64::INFINITY;
            let n = pa.pts.len();
            let segs = if pa.closed && n > 1 {
                n
            } else {
                n.saturating_sub(1)
            };
            for i in 0..segs {
                d = d.min(dist_point_lseg(p, pa.pts[i], pa.pts[(i + 1) % n]));
            }
            ff(d)
        }
        ("<->", ("point", "polygon")) | ("<->", ("polygon", "point")) => {
            let (p, po) = if pair.0 == "point" {
                (parse_point(&ta)?, parse_polygon(&tb)?)
            } else {
                (parse_point(&tb)?, parse_polygon(&ta)?)
            };
            if point_in_polygon(p, &po) {
                return ff(0.0);
            }
            let mut d = f64::INFINITY;
            let n = po.len();
            for i in 0..n {
                d = d.min(dist_point_lseg(p, po[i], po[(i + 1) % n]));
            }
            ff(d)
        }
        ("<->", ("lseg", "lseg")) => {
            let x = parse_lseg(&ta)?;
            let y = parse_lseg(&tb)?;
            ff(dist_seg_seg(x.0, x.1, y.0, y.1))
        }
        ("<->", ("lseg", "line")) | ("<->", ("line", "lseg")) => {
            let (s, l) = if pair.0 == "lseg" {
                (parse_lseg(&ta)?, parse_line(&tb)?)
            } else {
                (parse_lseg(&tb)?, parse_line(&ta)?)
            };
            // distance from segment to infinite line: 0 if an endpoint crosses or touches
            let d1 = dist_pt_lineval(s.0, &l);
            let d2 = dist_pt_lineval(s.1, &l);
            let s1 = l.a * s.0.0 + l.b * s.0.1 + l.c;
            let s2 = l.a * s.1.0 + l.b * s.1.1 + l.c;
            ff(if s1 * s2 <= 0.0 { 0.0 } else { d1.min(d2) })
        }
        ("<->", ("lseg", "box")) | ("<->", ("box", "lseg")) => {
            let (s, bx) = if pair.0 == "lseg" {
                (parse_lseg(&ta)?, parse_box(&tb)?)
            } else {
                (parse_lseg(&tb)?, parse_box(&ta)?)
            };
            // min over box edges
            let corners = [
                (bx.lx, bx.ly),
                (bx.lx, bx.hy),
                (bx.hx, bx.hy),
                (bx.hx, bx.ly),
            ];
            let mut d = dist_pt_box(s.0, &bx).min(dist_pt_box(s.1, &bx));
            for i in 0..4 {
                d = d.min(dist_seg_seg(s.0, s.1, corners[i], corners[(i + 1) % 4]));
            }
            ff(d)
        }
        ("<->", ("line", "line")) => {
            let x = parse_line(&ta)?;
            let y = parse_line(&tb)?;
            if fp_eq(x.a * y.b, y.a * x.b) {
                ff(dist_pt_lineval(line_pts(&x).0, &y))
            } else {
                ff(0.0)
            }
        }
        ("<->", ("box", "box")) => {
            let x = parse_box(&ta)?;
            let y = parse_box(&tb)?;
            let dx = if x.hx < y.lx {
                y.lx - x.hx
            } else if y.hx < x.lx {
                x.lx - y.hx
            } else {
                0.0
            };
            let dy = if x.hy < y.ly {
                y.ly - x.hy
            } else if y.hy < x.ly {
                x.ly - y.hy
            } else {
                0.0
            };
            ff((dx * dx + dy * dy).sqrt())
        }
        ("<->", ("point", "circle")) | ("<->", ("circle", "point")) => {
            let (p, c) = if pair.0 == "point" {
                (parse_point(&ta)?, parse_circle(&tb)?)
            } else {
                (parse_point(&tb)?, parse_circle(&ta)?)
            };
            ff((dist_point_point(p, (c.cx, c.cy)) - c.r).max(0.0))
        }
        ("<->", ("circle", "circle")) => {
            let x = parse_circle(&ta)?;
            let y = parse_circle(&tb)?;
            ff((dist_point_point((x.cx, x.cy), (y.cx, y.cy)) - x.r - y.r).max(0.0))
        }
        ("##", ("point", "lseg")) | ("##", ("lseg", "point")) => {
            let (p, s) = if pair.0 == "point" {
                (parse_point(&ta)?, parse_lseg(&tb)?)
            } else {
                (parse_point(&tb)?, parse_lseg(&ta)?)
            };
            pf(closest_point_on_lseg(p, s.0, s.1))
        }
        ("##", ("point", "line")) | ("##", ("line", "point")) => {
            let (p, l) = if pair.0 == "point" {
                (parse_point(&ta)?, parse_line(&tb)?)
            } else {
                (parse_point(&tb)?, parse_line(&ta)?)
            };
            pf(closest_pt_lineval(p, &l))
        }
        ("##", ("point", "box")) | ("##", ("box", "point")) => {
            let (p, bx) = if pair.0 == "point" {
                (parse_point(&ta)?, parse_box(&tb)?)
            } else {
                (parse_point(&tb)?, parse_box(&ta)?)
            };
            pf((p.0.clamp(bx.lx, bx.hx), p.1.clamp(bx.ly, bx.hy)))
        }
        ("##", ("line", "line")) => {
            let x = parse_line(&ta)?;
            let y = parse_line(&tb)?;
            let det = x.a * y.b - y.a * x.b;
            if fp_eq(det, 0.0) {
                return None;
            }
            pf(((x.b * y.c - y.b * x.c) / det, (y.a * x.c - x.a * y.c) / det))
        }
        ("##", ("lseg", "line")) | ("##", ("line", "lseg")) => {
            let (s, l) = if pair.0 == "lseg" {
                (parse_lseg(&ta)?, parse_line(&tb)?)
            } else {
                (parse_lseg(&tb)?, parse_line(&ta)?)
            };
            let c1 = closest_pt_lineval(s.0, &l);
            let c2 = closest_pt_lineval(s.1, &l);
            // closest point on the segment to the line: endpoint whose projection is nearer, unless crossing
            let s1 = l.a * s.0.0 + l.b * s.0.1 + l.c;
            let s2 = l.a * s.1.0 + l.b * s.1.1 + l.c;
            if s1 * s2 <= 0.0 {
                // intersection point of segment with line
                let t = s1 / (s1 - s2);
                pf((s.0.0 + t * (s.1.0 - s.0.0), s.0.1 + t * (s.1.1 - s.0.1)))
            } else if dist_pt_lineval(s.0, &l) <= dist_pt_lineval(s.1, &l) {
                pf(c1)
            } else {
                pf(c2)
            }
        }
        ("?#", ("lseg", "lseg")) => {
            let x = parse_lseg(&ta)?;
            let y = parse_lseg(&tb)?;
            bf(seg_intersect(x.0, x.1, y.0, y.1))
        }
        ("?#", ("lseg", "box")) | ("?#", ("box", "lseg")) => {
            let (s, bx) = if pair.0 == "lseg" {
                (parse_lseg(&ta)?, parse_box(&tb)?)
            } else {
                (parse_lseg(&tb)?, parse_box(&ta)?)
            };
            let inside =
                |p: (f64, f64)| p.0 >= bx.lx && p.0 <= bx.hx && p.1 >= bx.ly && p.1 <= bx.hy;
            let corners = [
                (bx.lx, bx.ly),
                (bx.lx, bx.hy),
                (bx.hx, bx.hy),
                (bx.hx, bx.ly),
            ];
            let mut hit = inside(s.0) || inside(s.1);
            for i in 0..4 {
                hit = hit || seg_intersect(s.0, s.1, corners[i], corners[(i + 1) % 4]);
            }
            bf(hit)
        }
        ("?#", ("line", "line")) => {
            let x = parse_line(&ta)?;
            let y = parse_line(&tb)?;
            bf(!fp_eq(x.a * y.b, y.a * x.b))
        }
        ("?#", ("line", "box")) | ("?#", ("box", "line")) => {
            let (l, bx) = if pair.0 == "line" {
                (parse_line(&ta)?, parse_box(&tb)?)
            } else {
                (parse_line(&tb)?, parse_box(&ta)?)
            };
            let corners = [
                (bx.lx, bx.ly),
                (bx.lx, bx.hy),
                (bx.hx, bx.hy),
                (bx.hx, bx.ly),
            ];
            let vals: Vec<f64> = corners
                .iter()
                .map(|p| l.a * p.0 + l.b * p.1 + l.c)
                .collect();
            bf(vals.iter().any(|v| *v >= 0.0) && vals.iter().any(|v| *v <= 0.0))
        }
        ("?||", ("lseg", "lseg")) => {
            let x = parse_lseg(&ta)?;
            let y = parse_lseg(&tb)?;
            bf(fp_eq(
                (x.1.0 - x.0.0) * (y.1.1 - y.0.1),
                (x.1.1 - x.0.1) * (y.1.0 - y.0.0),
            ))
        }
        ("?||", ("line", "line")) => {
            let x = parse_line(&ta)?;
            let y = parse_line(&tb)?;
            bf(fp_eq(x.a * y.b, y.a * x.b))
        }
        ("?-|", ("lseg", "lseg")) => {
            let x = parse_lseg(&ta)?;
            let y = parse_lseg(&tb)?;
            bf(fp_eq(
                (x.1.0 - x.0.0) * (y.1.0 - y.0.0) + (x.1.1 - x.0.1) * (y.1.1 - y.0.1),
                0.0,
            ))
        }
        ("?-|", ("line", "line")) => {
            let x = parse_line(&ta)?;
            let y = parse_line(&tb)?;
            bf(fp_eq(x.a * y.a + x.b * y.b, 0.0))
        }
        ("?-", ("point", "point")) => bf(point_horiz(parse_point(&ta)?, parse_point(&tb)?)),
        ("?|", ("point", "point")) => bf(point_vert(parse_point(&ta)?, parse_point(&tb)?)),
        ("~=", ("point", "point")) => bf({
            let x = parse_point(&ta)?;
            let y = parse_point(&tb)?;
            fp_eq(x.0, y.0) && fp_eq(x.1, y.1)
        }),
        ("~=", ("box", "box")) => {
            let x = parse_box(&ta)?;
            let y = parse_box(&tb)?;
            bf(fp_eq(x.hx, y.hx) && fp_eq(x.hy, y.hy) && fp_eq(x.lx, y.lx) && fp_eq(x.ly, y.ly))
        }
        ("~=", ("circle", "circle")) => {
            let x = parse_circle(&ta)?;
            let y = parse_circle(&tb)?;
            bf(fp_eq(x.cx, y.cx) && fp_eq(x.cy, y.cy) && fp_eq(x.r, y.r))
        }
        ("~=", ("polygon", "polygon")) => {
            let x = parse_polygon(&ta)?;
            let y = parse_polygon(&tb)?;
            bf(poly_same(&x, &y))
        }
        ("~=", ("lseg", "lseg")) => {
            let x = parse_lseg(&ta)?;
            let y = parse_lseg(&tb)?;
            bf((fp_eq(x.0.0, y.0.0)
                && fp_eq(x.0.1, y.0.1)
                && fp_eq(x.1.0, y.1.0)
                && fp_eq(x.1.1, y.1.1))
                || (fp_eq(x.0.0, y.1.0)
                    && fp_eq(x.0.1, y.1.1)
                    && fp_eq(x.1.0, y.0.0)
                    && fp_eq(x.1.1, y.0.1)))
        }
        ("<<|" | "&<|" | "|>>" | "|&>" | "<^" | ">^", _) => {
            let yedges = |t: &str, s: &str| -> Option<(f64, f64)> {
                match t {
                    "point" => {
                        let p = parse_point(s)?;
                        Some((p.1, p.1))
                    }
                    "box" => {
                        let b = parse_box(s)?;
                        Some((b.ly, b.hy))
                    }
                    "circle" => {
                        let c = parse_circle(s)?;
                        Some((c.cy - c.r, c.cy + c.r))
                    }
                    "polygon" => {
                        let b = polygon_bbox(&parse_polygon(s)?);
                        Some((b.ly, b.hy))
                    }
                    _ => None,
                }
            };
            let ea = yedges(pair.0, &ta)?;
            let eb = yedges(pair.1, &tb)?;
            bf(match op {
                "<<|" => ea.1 < eb.0,
                "&<|" => ea.1 <= eb.0,
                "|>>" => ea.0 > eb.1,
                "|&>" => ea.0 >= eb.1,
                "<^" => ea.1 <= eb.0,
                _ => ea.0 >= eb.1,
            })
        }
        ("#", ("lseg", "lseg")) => {
            let x = parse_lseg(&ta)?;
            let y = parse_lseg(&tb)?;
            if !seg_intersect(x.0, x.1, y.0, y.1) {
                return Some(Ok(Value::Null));
            }
            let det = (x.1.0 - x.0.0) * (y.1.1 - y.0.1) - (x.1.1 - x.0.1) * (y.1.0 - y.0.0);
            if fp_eq(det, 0.0) {
                return Some(Ok(Value::Null));
            }
            let t = ((y.0.0 - x.0.0) * (y.1.1 - y.0.1) - (y.0.1 - x.0.1) * (y.1.0 - y.0.0)) / det;
            pf((x.0.0 + t * (x.1.0 - x.0.0), x.0.1 + t * (x.1.1 - x.0.1)))
        }
        ("#", ("line", "line")) => {
            let x = parse_line(&ta)?;
            let y = parse_line(&tb)?;
            let det = x.a * y.b - y.a * x.b;
            if fp_eq(det, 0.0) {
                return Some(Ok(Value::Null));
            }
            pf(((x.b * y.c - y.b * x.c) / det, (y.a * x.c - x.a * y.c) / det))
        }
        ("#", ("box", "box")) => {
            let x = parse_box(&ta)?;
            let y = parse_box(&tb)?;
            let nb = GeoBox {
                hx: x.hx.min(y.hx),
                hy: x.hy.min(y.hy),
                lx: x.lx.max(y.lx),
                ly: x.ly.max(y.ly),
            };
            Some(Ok(Value::text(box_to_text(&nb))))
        }
        _ => None,
    }
}
pub(crate) fn poly_same(x: &[(f64, f64)], y: &[(f64, f64)]) -> bool {
    if x.len() != y.len() {
        return false;
    }
    // PG poly_same: same set of points (order-insensitive multiset)
    let mut ys: Vec<(f64, f64)> = y.to_vec();
    for p in x {
        if let Some(i) = ys.iter().position(|q| fp_eq(q.0, p.0) && fp_eq(q.1, p.1)) {
            ys.remove(i);
        } else {
            return false;
        }
    }
    ys.is_empty()
}
/// v2.58: prefix geo operators via __geo_prefix(op, operand).
pub(crate) fn eval_geo_prefix(
    op: &str,
    ty: Option<&str>,
    v: &Value,
) -> Option<Result<Value, ExecError>> {
    if matches!(v, Value::Null) {
        return Some(Ok(Value::Null));
    }
    let s = txt(v)?;
    let t = ty
        .map(|x| x.to_string())
        .or_else(|| infer_geo(&s).map(|x| x.to_string()))?;
    match (op, t.as_str()) {
        ("@@", "box") => {
            let b = parse_box(&s)?;
            Some(Ok(Value::text(point_to_text(
                (b.hx + b.lx) / 2.0,
                (b.hy + b.ly) / 2.0,
            ))))
        }
        ("@@", "circle") => {
            let c = parse_circle(&s)?;
            Some(Ok(Value::text(point_to_text(c.cx, c.cy))))
        }
        ("@@", "lseg") => {
            let x = parse_lseg(&s)?;
            Some(Ok(Value::text(point_to_text(
                (x.0.0 + x.1.0) / 2.0,
                (x.0.1 + x.1.1) / 2.0,
            ))))
        }
        ("@@", "polygon") => {
            let p = parse_polygon(&s)?;
            let c = polygon_center(&p);
            Some(Ok(Value::text(point_to_text(c.0, c.1))))
        }
        ("@@", "path") => {
            let p = parse_path(&s)?;
            let c = polygon_center(&p.pts);
            Some(Ok(Value::text(point_to_text(c.0, c.1))))
        }
        ("@@", "point") => Some(Ok(v.clone())),
        ("#", "polygon") => Some(Ok(Value::Int(parse_polygon(&s)?.len() as i64))),
        ("#", "path") => Some(Ok(Value::Int(parse_path(&s)?.pts.len() as i64))),
        ("@-@", "lseg") => {
            let x = parse_lseg(&s)?;
            Some(Ok(Value::Float(lseg_length(x.0, x.1))))
        }
        ("@-@", "path") => {
            let p = parse_path(&s)?;
            Some(Ok(Value::Float(path_length(&p.pts, p.closed))))
        }
        ("?-", "lseg") => {
            let x = parse_lseg(&s)?;
            Some(Ok(Value::Bool(point_horiz(x.0, x.1))))
        }
        ("?|", "lseg") => {
            let x = parse_lseg(&s)?;
            Some(Ok(Value::Bool(point_vert(x.0, x.1))))
        }
        ("?-", "line") => {
            let l = parse_line(&s)?;
            Some(Ok(Value::Bool(fp_eq(l.a, 0.0))))
        }
        ("?|", "line") => {
            let l = parse_line(&s)?;
            Some(Ok(Value::Bool(fp_eq(l.b, 0.0))))
        }
        _ => None,
    }
}
/// v2.58: geo comparison for CmpOp when both sides share a geo type.
/// Eq uses exact sameness; ordering uses PG's area/length keys.
pub(crate) fn eval_geo_cmp(
    ty: &str,
    op: crate::sql::CmpOp,
    a: &Value,
    b: &Value,
) -> Option<Result<Value, ExecError>> {
    use crate::sql::CmpOp;
    if matches!(a, Value::Null) || matches!(b, Value::Null) {
        return Some(Ok(Value::Null));
    }
    let (ta, tb) = (txt(a)?, txt(b)?);
    let ord_of = |eq: bool, ord: std::cmp::Ordering| -> bool {
        match op {
            CmpOp::Eq => eq,
            CmpOp::Ne => !eq,
            CmpOp::Lt => ord == std::cmp::Ordering::Less,
            CmpOp::Le => ord != std::cmp::Ordering::Greater,
            CmpOp::Gt => ord == std::cmp::Ordering::Greater,
            CmpOp::Ge => ord != std::cmp::Ordering::Less,
            CmpOp::ImageEq => eq,
        }
    };
    let r = match ty {
        "point" => {
            let x = parse_point(&ta)?;
            let y = parse_point(&tb)?;
            let eq = point_eq_pt(x, y);
            ord_of(eq, std::cmp::Ordering::Equal)
        }
        "box" => {
            let x = parse_box(&ta)?;
            let y = parse_box(&tb)?;
            let eq = fp_eq(box_area(&x), box_area(&y));
            ord_of(eq, geo_f64_cmp(box_area(&x), box_area(&y)))
        }
        "circle" => {
            let x = parse_circle(&ta)?;
            let y = parse_circle(&tb)?;
            let eq = fp_eq(circle_area(&x), circle_area(&y));
            ord_of(eq, geo_f64_cmp(circle_area(&x), circle_area(&y)))
        }
        "lseg" => {
            let x = parse_lseg(&ta)?;
            let y = parse_lseg(&tb)?;
            let eq = point_eq_pt(x.0, y.0) && point_eq_pt(x.1, y.1);
            ord_of(
                eq,
                geo_f64_cmp(lseg_length(x.0, x.1), lseg_length(y.0, y.1)),
            )
        }
        "polygon" => {
            let x = parse_polygon(&ta)?;
            let y = parse_polygon(&tb)?;
            let eq = poly_same(&x, &y);
            if !matches!(op, CmpOp::Eq | CmpOp::Ne | CmpOp::ImageEq) {
                return None;
            }
            ord_of(eq, std::cmp::Ordering::Equal)
        }
        "line" => {
            let x = parse_line(&ta)?;
            let y = parse_line(&tb)?;
            let norm = |l: &GeoLine| {
                let d = (l.a * l.a + l.b * l.b).sqrt();
                let s = if l.a < 0.0 || (l.a == 0.0 && l.b < 0.0) {
                    -1.0
                } else {
                    1.0
                };
                (l.a * s / d, l.b * s / d, l.c * s / d)
            };
            // PG line_eq compares the stored (A,B,C) directly
            // (no normalization), with float8_eq NaN semantics.
            // PG line_eq is float8_eq on (A,B,C): exact, NaN=NaN.
            let feq = |a: f64, b: f64| (a.is_nan() && b.is_nan()) || a == b;
            let _ = &norm;
            let eq = feq(x.a, y.a) && feq(x.b, y.b) && feq(x.c, y.c);
            if !matches!(op, CmpOp::Eq | CmpOp::Ne | CmpOp::ImageEq) {
                return None;
            }
            ord_of(eq, std::cmp::Ordering::Equal)
        }
        "path" => {
            let x = parse_path(&ta)?;
            let y = parse_path(&tb)?;
            let eq = x.closed == y.closed
                && x.pts.len() == y.pts.len()
                && x.pts
                    .iter()
                    .zip(y.pts.iter())
                    .all(|(p, q)| fp_eq(p.0, q.0) && fp_eq(p.1, q.1));
            if !matches!(op, CmpOp::Eq | CmpOp::Ne | CmpOp::ImageEq) {
                return None;
            }
            ord_of(eq, std::cmp::Ordering::Equal)
        }
        _ => return None,
    };
    Some(Ok(Value::Bool(r)))
}
/// v2.58: Arith-node geometry: << / >> strict position for point/box/
/// circle/polygon pairs (PG point_left etc. via boundbox for shapes),
/// and point + - * / (complex arithmetic; division by (0,0) is 22012
/// in PG point_div — the caller surfaces it).
pub(crate) fn eval_geo_arith(
    op: &crate::sql::ArithOp,
    lt: Option<&str>,
    rt: Option<&str>,
    a: &Value,
    b: &Value,
) -> Option<Result<Value, ExecError>> {
    use crate::sql::ArithOp;
    if matches!(a, Value::Null) || matches!(b, Value::Null) {
        return Some(Ok(Value::Null));
    }
    let (ta, tb) = (txt(a)?, txt(b)?);
    let (la, lb) = geo_type_of(lt, rt, a, b);
    let pair = (la.as_deref(), lb.as_deref());
    match op {
        ArithOp::Shl | ArithOp::Shr => {
            // strictly left: a's high.x < b's low.x (point: x < x)
            let edges = |t: Option<&str>, s: &str| -> Option<(f64, f64)> {
                match t {
                    Some("point") => {
                        let p = parse_point(s)?;
                        Some((p.0, p.0))
                    }
                    Some("box") => {
                        let bx = parse_box(s)?;
                        Some((bx.lx, bx.hx))
                    }
                    Some("circle") => {
                        let c = parse_circle(s)?;
                        Some((c.cx - c.r, c.cx + c.r))
                    }
                    Some("polygon") => {
                        let bx = polygon_bbox(&parse_polygon(s)?);
                        Some((bx.lx, bx.hx))
                    }
                    _ => None,
                }
            };
            let ea = edges(pair.0, &ta)?;
            let eb = edges(pair.1, &tb)?;
            let left_strict = ea.1 < eb.0;
            let right_strict = ea.0 > eb.1;
            Some(Ok(Value::Bool(if matches!(op, ArithOp::Shl) {
                left_strict
            } else {
                right_strict
            })))
        }
        ArithOp::Add | ArithOp::Sub | ArithOp::Mul | ArithOp::Div
            if pair == (Some("point"), Some("point")) =>
        {
            let x = parse_point(&ta)?;
            let y = parse_point(&tb)?;
            let r = match op {
                ArithOp::Add => point_add(x, y),
                ArithOp::Sub => point_sub(x, y),
                ArithOp::Mul => point_mul(x, y),
                _ => {
                    if fp_eq(y.0, 0.0) && fp_eq(y.1, 0.0) {
                        return Some(Err(exec_err("22012", "division by zero".to_string())));
                    }
                    point_div(x, y)
                }
            };
            // v2.58: PG float8 discipline for point_mul/point_div:
            // elementary products overflowing to inf or underflowing
            // to zero (nonzero finite factors), and an infinite
            // result from finite inputs, are 22003.
            if matches!(op, ArithOp::Mul | ArithOp::Div) {
                let prods = [x.0 * y.0, x.0 * y.1, x.1 * y.0, x.1 * y.1];
                let facs = [(x.0, y.0), (x.0, y.1), (x.1, y.0), (x.1, y.1)];
                for (pr, (fa, fb)) in prods.iter().zip(facs.iter()) {
                    if fa.is_finite()
                        && fb.is_finite()
                        && *fa != 0.0
                        && *fb != 0.0
                        && (pr.is_infinite() || *pr == 0.0)
                    {
                        return Some(Err(exec_err(
                            "22003",
                            "value out of range for type double precision".to_string(),
                        )));
                    }
                }
                if (r.0.is_infinite() || r.1.is_infinite())
                    && x.0.is_finite()
                    && x.1.is_finite()
                    && y.0.is_finite()
                    && y.1.is_finite()
                {
                    return Some(Err(exec_err(
                        "22003",
                        "value out of range for type double precision".to_string(),
                    )));
                }
            }
            Some(Ok(Value::text(point_to_text(r.0, r.1))))
        }
        ArithOp::BitXor => {
            // v2.58: binary # (intersection) rides the bitxor node.
            return eval_geo_user_op("#", lt, rt, a, b);
        }
        ArithOp::Add | ArithOp::Sub if pair.0 == Some("box") && pair.1 == Some("point") => {
            let bx = parse_box(&ta)?;
            let p = parse_point(&tb)?;
            let sgn = if matches!(op, ArithOp::Add) {
                1.0
            } else {
                -1.0
            };
            let nb = GeoBox {
                hx: bx.hx + sgn * p.0,
                hy: bx.hy + sgn * p.1,
                lx: bx.lx + sgn * p.0,
                ly: bx.ly + sgn * p.1,
            };
            Some(Ok(Value::text(box_to_text(&nb))))
        }
        ArithOp::Mul if pair.0 == Some("box") && pair.1 == Some("point") => {
            // PG box_mul: scale box corners by point (complex mult on corners relative origin)
            let bx = parse_box(&ta)?;
            let p = parse_point(&tb)?;
            let hi = point_mul((bx.hx, bx.hy), p);
            let lo = point_mul((bx.lx, bx.ly), p);
            let nb = GeoBox {
                hx: hi.0.max(lo.0),
                hy: hi.1.max(lo.1),
                lx: hi.0.min(lo.0),
                ly: hi.1.min(lo.1),
            };
            Some(Ok(Value::text(box_to_text(&nb))))
        }
        ArithOp::Div if pair.0 == Some("box") && pair.1 == Some("point") => {
            let bx = parse_box(&ta)?;
            let p = parse_point(&tb)?;
            if fp_eq(p.0, 0.0) && fp_eq(p.1, 0.0) {
                return Some(Err(exec_err("22012", "division by zero".to_string())));
            }
            let hi = point_div((bx.hx, bx.hy), p);
            let lo = point_div((bx.lx, bx.ly), p);
            let nb = GeoBox {
                hx: hi.0.max(lo.0),
                hy: hi.1.max(lo.1),
                lx: hi.0.min(lo.0),
                ly: hi.1.min(lo.1),
            };
            Some(Ok(Value::text(box_to_text(&nb))))
        }
        _ => None,
    }
}
