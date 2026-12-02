//! Concentric stock layers. Each developed cell is classified with a
//! swept-cutter bound, then neighboring cells are united and offset on the
//! periodic cylinder. A layer never follows a raw, uncompensated section.
use super::{count, spiral, Output, Surface, MIN_RADIUS, MOTION_BUDGET};
use cam_geo::{Contour, JoinStyle, Point, Polygon};
use cam_model::{AdaptiveParams, RotaryRoughStyle};
use rayon::prelude::*;
use std::f64::consts::TAU;

const GRID_BUDGET: usize = 600_000;

struct Grid {
    floors: Vec<f64>,
    min_axial: f64,
    dx: f64,
    da: f64,
    columns: usize,
    rows: usize,
}

impl Grid {
    fn build(surface: &Surface, axial: [f64; 2], spacing: f64) -> Result<Self, String> {
        let span = axial[1] - axial[0];
        let columns = count(span, spacing)?;
        let rows = count(
            TAU,
            (spacing / surface.blank.radius).min(3_f64.to_radians()),
        )?;
        if columns.saturating_mul(rows) > GRID_BUDGET {
            return Err("Rotary roughing exceeds the layer sampling budget; increase stepover or reduce the axial range".into());
        }
        let dx = span / columns as f64;
        let da = TAU / rows as f64;
        let mut floors = vec![0.; columns * rows];
        floors
            .par_iter_mut()
            .enumerate()
            .with_min_len(64)
            .for_each(|(i, value)| {
                if !surface.cancel.is_cancelled() {
                    let u = axial[0] + (i % columns) as f64 * dx + dx * 0.5;
                    let angle = (i / columns) as f64 * da + da * 0.5;
                    *value = surface.height([u, angle], dx * 0.5, da * 0.5).unwrap_or(0.);
                }
            });
        Ok(Self {
            floors,
            min_axial: axial[0],
            dx,
            da,
            columns,
            rows,
        })
    }

    fn x(&self, column: usize) -> f64 {
        self.min_axial + self.dx * column as f64
    }

    fn layer(&self, z: f64) -> Vec<bool> {
        self.floors
            .iter()
            .map(|floor| *floor + cam_geo::GRID_MM * 8. <= z)
            .collect()
    }
}

pub(super) fn passes(
    surface: &Surface,
    output: &mut Output,
    params: AdaptiveParams,
    axial: [f64; 2],
    reverse: bool,
) -> Result<(), String> {
    let rotary = params.rotary.unwrap();
    let spacing = params.optimal_load;
    let tolerance = params.tolerance;
    if !spacing.is_finite()
        || spacing <= 0.
        || spacing > surface.cutter_diameter
        || !tolerance.is_finite()
        || tolerance <= 0.
    {
        return Err("Rotary roughing requires positive tolerance and a stepover no larger than the cutter diameter".into());
    }
    let blank = surface.blank.radius;
    let offset = surface.offset.abs();
    let minimum = (offset.hypot(MIN_RADIUS) + 1e-6).max(rotary.inner_radius.unwrap_or(0.));
    if rotary
        .inner_radius
        .is_some_and(|r| !r.is_finite() || r <= offset)
        || minimum >= blank
        || !params.stepdown.is_finite()
        || params.stepdown <= 0.
    {
        return Err("Rotary roughing requires positive stepdown and an inner radius between the tool offset and the blank radius".into());
    }
    let (outer, minimum) = surface.cutting.map_or((blank, minimum), |heights| {
        (
            blank.min(offset.hypot(heights.top.max(0.))),
            minimum.max(offset.hypot(heights.bottom.max(0.))),
        )
    });
    if minimum >= outer {
        return Ok(());
    }
    let grid = Grid::build(surface, axial, (spacing / 3.).min(0.45))?;
    let lowest_floor = grid.floors.iter().copied().fold(f64::INFINITY, f64::min);
    let minimum = minimum.max(offset.hypot(lowest_floor.max(0.) + cam_geo::GRID_MM * 8.));
    if minimum >= outer {
        return Ok(());
    }
    let levels = count(outer - minimum, params.stepdown)?;
    if levels > 2000 || levels.saturating_mul(grid.floors.len()) > 60_000_000 {
        return Err(
            "Rotary roughing exceeds the depth budget; increase stepdown or stepover".into(),
        );
    }
    for level in 1..=levels {
        if surface.cancel.is_cancelled() {
            return Err("Rotary roughing cancelled".into());
        }
        let radius = (outer - level as f64 * params.stepdown).max(minimum);
        let z = ((radius - offset) * (radius + offset)).sqrt();
        let mut clear = grid.layer(z);
        let direction = if params.climb { 1. } else { -1. };
        if rotary.style == RotaryRoughStyle::OffsetAndSpiral {
            // Complete circumferential bands can use an uninterrupted spiral.
            // Retain the offset strategy in interrupted bands and pockets.
            let belt: Vec<_> = (0..grid.columns)
                .map(|i| (0..grid.rows).all(|row| clear[row * grid.columns + i]))
                .collect();
            let mut bands: Vec<_> = runs(&belt).collect();
            if reverse {
                bands.reverse();
            }
            for run in bands {
                let mut ends = [grid.x(run.start), grid.x(run.end)];
                if reverse {
                    ends.reverse();
                }
                let path = spiral(ends, spacing)?;
                let phase = params
                    .start
                    .or(params.end)
                    .map_or(0., |xy| surface.preferred_angle(xy, z));
                emit(
                    surface,
                    output,
                    path.into_iter().map(|[u, a]| [u, a * direction + phase]),
                    z,
                    tolerance,
                    axial,
                )?;
            }
            for row in clear.chunks_exact_mut(grid.columns) {
                for (safe, belt) in row.iter_mut().zip(&belt) {
                    *safe &= !belt;
                }
            }
        }
        offset_paths(
            surface, output, &grid, &clear, radius, z, spacing, tolerance, direction, reverse,
            params,
        )?;
    }
    output.finish_path(surface, axial)
}

fn runs(values: &[bool]) -> impl Iterator<Item = std::ops::Range<usize>> + '_ {
    let mut i = 0;
    std::iter::from_fn(move || {
        while i < values.len() && !values[i] {
            i += 1;
        }
        let start = i;
        while i < values.len() && values[i] {
            i += 1;
        }
        (start < i).then_some(start..i)
    })
}

#[allow(clippy::too_many_arguments)]
fn offset_paths(
    surface: &Surface,
    output: &mut Output,
    grid: &Grid,
    clear: &[bool],
    radius: f64,
    z: f64,
    step: f64,
    tolerance: f64,
    direction: f64,
    reverse: bool,
    params: AdaptiveParams,
) -> Result<(), String> {
    let circumference = TAU * radius;
    let dy = grid.da * radius;
    // Repeat the neighboring revolutions so neither union nor offset treats
    // the seam as a wall. Only emit the middle revolution.
    let mut strips = Vec::new();
    for (row, cells) in clear.chunks_exact(grid.columns).enumerate() {
        for run in runs(cells) {
            for turn in [-1., 0., 1.] {
                let x = [grid.x(run.start), grid.x(run.end)];
                let y = [row as f64 * dy, (row + 1) as f64 * dy].map(|y| y + turn * circumference);
                strips.push(
                    Polygon::new(Contour::new(vec![
                        Point::new(x[0], y[0]),
                        Point::new(x[1], y[0]),
                        Point::new(x[1], y[1]),
                        Point::new(x[0], y[1]),
                    ]))
                    .map_err(|e| e.to_string())?,
                );
            }
        }
    }
    if strips.is_empty() {
        return Ok(());
    }
    let regions = cam_geo::union(&strips, &[]).map_err(|e| e.to_string())?;
    // The overlap is inward from certified cell edges to contain rounding at
    // the integer geometry grid. Compute every offset from the same boundary.
    let mut distance = cam_geo::GRID_MM * 8.;
    // In a developed period the farthest safe point is at most half the
    // axial domain width from an axial boundary.
    let passes = count(grid.dx * grid.columns as f64 * 0.5, step)? + 1;
    for _ in 0..passes {
        if surface.cancel.is_cancelled() {
            return Err("Rotary roughing cancelled".into());
        }
        let rings =
            cam_geo::offset(&regions, -distance, JoinStyle::Round).map_err(|e| e.to_string())?;
        if rings.is_empty() {
            break;
        }
        let mut paths: Vec<_> = rings
            .iter()
            .flat_map(|ring| std::iter::once(ring.outer()).chain(ring.holes()))
            .flat_map(|contour| clip_turn(contour.points(), circumference))
            .collect();
        paths.sort_by(|a, b| {
            let order = a[0].x.total_cmp(&b[0].x);
            if reverse {
                order.reverse()
            } else {
                order
            }
        });
        if direction < 0. {
            for path in &mut paths {
                path.reverse();
            }
        }
        prefer_endpoints(surface, &mut paths, params, z, radius);
        let axial = [grid.min_axial, grid.x(grid.columns)];
        for path in paths {
            emit(
                surface,
                output,
                path.into_iter().map(|p| [p.x, p.y / radius]),
                z,
                tolerance,
                axial,
            )?;
        }
        distance += step;
    }
    Ok(())
}

fn prefer_endpoints(
    surface: &Surface,
    paths: &mut [Vec<Point>],
    params: AdaptiveParams,
    z: f64,
    radius: f64,
) {
    let distance = |p: Point, xy: [f64; 2]| {
        let angle = surface.blank.contact_point([p.x, p.y / radius])[1];
        let across = surface.offset * angle.cos() + z * angle.sin();
        let point = surface.blank.point(p.x, across, z);
        (point.x - xy[0]).hypot(point.y - xy[1])
    };
    if let Some(xy) = params.start {
        if let Some((index, _)) = paths
            .iter()
            .enumerate()
            .min_by(|(_, a), (_, b)| distance(a[0], xy).total_cmp(&distance(b[0], xy)))
        {
            paths[..=index].rotate_right(1);
        }
    }
    if let Some(xy) = params.end {
        let start = usize::from(params.start.is_some());
        if let Some(tail) = paths.get_mut(start..) {
            if let Some((index, _)) = tail.iter().enumerate().min_by(|(_, a), (_, b)| {
                distance(*a.last().unwrap(), xy).total_cmp(&distance(*b.last().unwrap(), xy))
            }) {
                tail[index..].rotate_left(1);
            }
        }
    }
}

/// Clip a ring to one revolution while retaining adjacent segments in the
/// same path. A seam crossing may require a retract between two partial cuts.
fn clip_turn(points: &[Point], circumference: f64) -> Vec<Vec<Point>> {
    let mut paths = Vec::new();
    let mut path = Vec::<Point>::new();
    for (&a, &b) in points.iter().zip(points.iter().cycle().skip(1)) {
        let dy = b.y - a.y;
        let (lo, hi) = if dy.abs() < 1e-10 {
            if a.y >= 0. && a.y < circumference {
                (0., 1.)
            } else {
                (1., 0.)
            }
        } else {
            let at_start = -a.y / dy;
            let at_end = (circumference - a.y) / dy;
            (at_start.min(at_end).max(0.), at_start.max(at_end).min(1.))
        };
        if hi <= lo + 1e-10 {
            continue;
        }
        let along = |t| Point::new(a.x + (b.x - a.x) * t, a.y + dy * t);
        let first = along(lo);
        if path
            .last()
            .is_some_and(|p| (p.x - first.x).hypot(p.y - first.y) > 1e-7)
        {
            paths.push(std::mem::take(&mut path));
        }
        if path.is_empty() {
            path.push(first);
        }
        path.push(along(hi));
    }
    if !path.is_empty() {
        paths.push(path);
    }
    paths
}

fn emit(
    surface: &Surface,
    output: &mut Output,
    path: impl Iterator<Item = [f64; 2]>,
    z: f64,
    tolerance: f64,
    axial: [f64; 2],
) -> Result<(), String> {
    let mut points = Vec::<[f64; 3]>::new();
    let radius = z.hypot(output.offset);
    let max_angle = (2. * (1. - (tolerance / radius).min(0.5)).acos()).min(5_f64.to_radians());
    for last in path {
        if let Some(&[u, angle, _]) = points.last() {
            let first = [u, angle];
            let count = count(last[1] - angle, max_angle)?;
            if output.program.len() + points.len() + count >= MOTION_BUDGET
                || surface.cancel.is_cancelled()
            {
                return Err("Rotary roughing exceeded its motion budget or was cancelled".into());
            }
            for i in 1..=count {
                let [u, a] = super::interpolate(first, last, i as f64 / count as f64);
                points.push([u, a, z]);
            }
        } else {
            points.push([last[0], last[1], z]);
        }
    }
    output.path(surface, &points, axial)
}
