//! Model-driven fourth-axis machining. Toolpaths use axial millimetres and
//! absolute rotary radians internally, then emit the common rotary CL-data.
mod contact;
mod linking;
mod roughing;

use self::contact::{Contact, Cutter};
use self::linking::Linking;
use crate::{CancelToken, Diagnostic, JobEnv, StrategyResult};
use cam_cldata::{MoveKind, Point3, Program, Step, Tag};
use cam_model::{
    CuttingHeights, Document, GeometryState, Operation, RotaryAxis, RotaryFinishStyle,
    RotaryFinishing, StockToLeave,
};
use rayon::prelude::*;
use std::f64::consts::TAU;

const MOTION_BUDGET: usize = 2_000_000;
const PASS_BUDGET: usize = 10_000;
const MIN_RADIUS: f64 = 0.02;
pub const ROTARY_SURFACE_REVISION: u32 = 3;

#[derive(Clone, Copy, Debug)]
pub(super) struct Blank {
    pub axis: RotaryAxis,
    pub center: [f64; 3],
    radius: f64,
    axial: [f64; 2],
    fixture_radius: f64,
    clearance_gap: f64,
}

impl Blank {
    pub(super) fn resolve(doc: &Document) -> Result<Self, String> {
        let setup = doc.setup();
        // The planner's CAD bindings and fixtures are already in setup axes.
        // Round-stock sizing, however, resolves its references in world space.
        let world_document;
        let stock_doc = if setup.frame.world_from_setup == Default::default() {
            doc
        } else {
            let rotation = setup.frame.world_from_setup.rotation;
            let inverse = cam_model::SetupFrame {
                world_from_setup: cam_model::RigidTransform {
                    rotation: std::array::from_fn(|i| std::array::from_fn(|j| rotation[j][i])),
                    ..Default::default()
                },
                ..Default::default()
            };
            world_document = Document {
                geometry: doc.geometry.geometry_in_setup(&inverse)?,
                ..doc.clone()
            };
            &world_document
        };
        let (frame, min, max) = stock_doc
            .round_stock_geometry(setup)?
            .ok_or("Rotary machining needs Fixed Round or Relative Round stock")?;
        let to_setup = |point| setup.frame.to_setup_vector(frame.to_world_vector(point));
        let axis = to_setup([0., 0., 1.]);
        let along = if (axis[0].abs() - 1.).abs() < 1e-8 && axis[1].hypot(axis[2]) < 1e-8 {
            RotaryAxis::A
        } else if (axis[1].abs() - 1.).abs() < 1e-8 && axis[0].hypot(axis[2]) < 1e-8 {
            RotaryAxis::B
        } else {
            return Err("Align the round stock with setup X for A or setup Y for B".into());
        };
        let axial_i = usize::from(axis_is_b(along));
        let mid = [(min[0] + max[0]) * 0.5, (min[1] + max[1]) * 0.5];
        let first = to_setup([mid[0], mid[1], min[2]]);
        let last = to_setup([mid[0], mid[1], max[2]]);
        let axial = [
            first[axial_i].min(last[axial_i]),
            first[axial_i].max(last[axial_i]),
        ];
        let mut center = first;
        center[axial_i] = 0.;
        let radius = (max[0] - min[0]) * 0.5;
        let clearance_gap = setup.heights.clearance - setup.heights.top_of_stock;
        if !radius.is_finite()
            || radius <= MIN_RADIUS
            || axial[1] <= axial[0]
            || center.iter().chain(&axial).any(|v| !v.is_finite())
            || !clearance_gap.is_finite()
        {
            return Err(
                "Rotary machining needs finite round stock dimensions and clearance".into(),
            );
        }
        let across = 1 - axial_i;
        let mut fixture_radius: f64 = 0.;
        for fixture in setup.fixture_envelopes(&doc.geometry)? {
            for v in [fixture.min[across], fixture.max[across]] {
                for z in [fixture.min[2], fixture.max[2]] {
                    fixture_radius = fixture_radius.max((v - center[across]).hypot(z - center[2]));
                }
            }
        }
        Ok(Self {
            axis: along,
            center,
            radius,
            axial,
            fixture_radius,
            clearance_gap,
        })
    }

    fn local(self, point: [f64; 3]) -> [f64; 3] {
        let u = usize::from(axis_is_b(self.axis));
        let v = 1 - u;
        [
            point[u],
            point[v] - self.center[v],
            point[2] - self.center[2],
        ]
    }

    fn point(self, axial: f64, offset: f64, z: f64) -> Point3 {
        let z = z + self.center[2];
        match self.axis {
            RotaryAxis::A => Point3::new(axial, self.center[1] + offset, z),
            RotaryAxis::B => Point3::new(self.center[0] + offset, axial, z),
        }
    }

    fn contact_point(self, sample: [f64; 2]) -> [f64; 2] {
        // Workpiece rotation into the fixed cutter frame. A and B have opposite
        // signs when expressed in the common [axial, transverse, Z] basis.
        [
            sample[0],
            if axis_is_b(self.axis) {
                -sample[1]
            } else {
                sample[1]
            },
        ]
    }
}

fn axis_is_b(axis: RotaryAxis) -> bool {
    axis == RotaryAxis::B
}

pub(super) fn compute(
    operation: &Operation,
    env: &JobEnv,
    cancel: &CancelToken,
    allowance: StockToLeave,
    geometry: &GeometryState,
    blank: &Result<Blank, String>,
    cutting: Option<CuttingHeights>,
) -> StrategyResult {
    let program = (|| -> Result<Program, String> {
        let blank = *blank.as_ref().map_err(Clone::clone)?;
        let binding = geometry
            .bindings
            .get(&operation.id())
            .ok_or("Select a solid or faces for rotary machining")?;
        let source = cam_geometry3d::resolve_rotary_surface(geometry, binding)?;
        let tool = env
            .tool(operation.tools()[0])
            .ok_or("Rotary machining needs a tool")?;
        let cutter = Cutter::new(tool, allowance)?;
        let settings = operation
            .rotary_surface()
            .ok_or("Rotary machining settings are missing")?;
        let offset = settings.tool_offset;
        if !offset.is_finite() || offset.abs() >= blank.radius {
            return Err("Rotary tool offset must stay within the round blank radius".into());
        }
        let model_axial = source
            .selected
            .iter()
            .flatten()
            .map(|p| blank.local(*p)[0])
            .fold([f64::INFINITY, f64::NEG_INFINITY], |[min, max], u| {
                [min.min(u), max.max(u)]
            });
        let axial = settings.axial_limits.unwrap_or(model_axial);
        cam_model::RotarySurface::validate_axial_limits(axial)?;
        let full_selection = source.triangles.len() == source.selected.len();
        let mesh_error = source.error_bound;
        let contact = Contact::new(
            source
                .triangles
                .into_iter()
                .map(|t| t.map(|p| blank.local(p)))
                .collect(),
            mesh_error,
            cancel,
        )?;
        let selected = if !full_selection && matches!(operation, Operation::Parallel(_)) {
            Some(Contact::new(
                source
                    .selected
                    .into_iter()
                    .map(|t| t.map(|p| blank.local(p)))
                    .collect(),
                mesh_error,
                cancel,
            )?)
        } else {
            None
        };
        let air = blank
            .radius
            .max(blank.fixture_radius)
            .max(contact.max_radius + mesh_error)
            + 0.1;
        let (clearance, retract) = if cutting.is_some() {
            let retract = (env.heights.retract - blank.center[2]).max(air);
            (
                (env.heights.clearance - blank.center[2]).max(retract),
                retract,
            )
        } else {
            let clearance = (air + (blank.clearance_gap - 0.1).max(0.))
                .max(env.heights.clearance - blank.center[2]);
            (clearance, clearance)
        };
        let (feed, plunge, linking) = match operation {
            Operation::Adaptive(op) => (
                op.params.feed,
                op.params.plunge_feed,
                Linking::adaptive(op.params, op.entry_feeds)?,
            ),
            Operation::Parallel(op) => (
                op.params.feed,
                op.params.plunge_feed,
                Linking::parallel(op.params)?,
            ),
            _ => return Err("This operation does not support rotary surfaces".into()),
        };
        if [feed, plunge, clearance]
            .iter()
            .any(|v| !v.is_finite() || *v <= 0.)
        {
            return Err(
                "Rotary machining requires positive cutting and plunge feeds and finite clearance"
                    .into(),
            );
        }
        let mut output = Output {
            blank,
            offset,
            clearance,
            retract,
            air,
            feed,
            plunge,
            id: operation.id(),
            program: Program::new(),
            previous: None,
            outgoing: None,
            linking,
        };
        let surface = Surface {
            contact,
            selected,
            cutter,
            cutter_diameter: tool.diameter,
            blank,
            offset,
            cancel,
            cutting: cutting.map(|h| CuttingHeights {
                top: h.top - blank.center[2],
                bottom: h.bottom - blank.center[2],
            }),
        };
        match operation {
            Operation::Adaptive(op) => {
                let stock_limits = [
                    axial[0].min(axial[1]).max(blank.axial[0]),
                    axial[0].max(axial[1]).min(blank.axial[1]),
                ];
                if stock_limits[1] <= stock_limits[0] {
                    return Err("Rotary roughing limits do not overlap the round blank".into());
                }
                roughing::passes(
                    &surface,
                    &mut output,
                    op.params,
                    stock_limits,
                    axial[0] > axial[1],
                )?;
            }
            Operation::Parallel(op) => {
                finish(&surface, &mut output, op.params, axial)?;
            }
            _ => unreachable!(),
        }
        output.program.validate().map_err(|e| e.to_string())?;
        Ok(output.program)
    })();
    if cancel.is_cancelled() {
        return StrategyResult {
            cancelled: true,
            ..Default::default()
        };
    }
    match program {
        Ok(program) if program.is_empty() => StrategyResult {
            diagnostics: vec![Diagnostic::warning(
                "No reachable rotary cutting passes within the selected limits",
            )],
            ..Default::default()
        },
        Ok(program) => StrategyResult {
            program,
            ..Default::default()
        },
        Err(reason) => StrategyResult {
            diagnostics: vec![Diagnostic::error(reason)],
            ..Default::default()
        },
    }
}

struct Surface<'a> {
    contact: Contact,
    selected: Option<Contact>,
    cutter: Cutter,
    cutter_diameter: f64,
    blank: Blank,
    offset: f64,
    cancel: &'a CancelToken,
    cutting: Option<CuttingHeights>,
}

impl Surface<'_> {
    fn preferred_angle(&self, xy: [f64; 2], z: f64) -> f64 {
        let transverse = usize::from(!axis_is_b(self.blank.axis));
        let across = xy[transverse] - self.blank.center[transverse];
        let angle = (across / z.hypot(self.offset)).clamp(-1., 1.).asin() - self.offset.atan2(z);
        self.blank.contact_point([0., angle])[1]
    }

    fn height(&self, sample: [f64; 2], half_axial: f64, half_angle: f64) -> Option<f64> {
        self.contact.height(
            &self.cutter,
            self.blank.contact_point(sample),
            self.offset,
            half_axial,
            half_angle,
        )
    }

    fn finish_height(&self, point: [f64; 2], tolerance: f64) -> Option<f64> {
        let height = self.height(point, 0., 0.)?;
        if height <= MIN_RADIUS {
            return None;
        }
        if let Some(selected) = &self.selected {
            let selected = selected.height(
                &self.cutter,
                self.blank.contact_point(point),
                self.offset,
                0.,
                0.,
            )?;
            if height - selected > tolerance {
                return None;
            }
        }
        let height = self
            .cutting
            .map_or(height, |limits| height.max(limits.bottom));
        if self
            .cutting
            .is_some_and(|limits| height > limits.top + tolerance)
        {
            return None;
        }
        Some(height)
    }
}

struct Output {
    blank: Blank,
    offset: f64,
    clearance: f64,
    retract: f64,
    air: f64,
    feed: f64,
    plunge: f64,
    id: u32,
    program: Program,
    previous: Option<[f64; 3]>,
    outgoing: Option<[f64; 3]>,
    linking: Linking,
}

impl Output {
    fn move_to(&mut self, to: [f64; 3], feed: Option<f64>, kind: MoveKind) -> Result<(), String> {
        if self.program.len() >= MOTION_BUDGET {
            return Err("Rotary toolpath exceeds the motion budget; increase tolerance or stepover, or reduce the machining range".into());
        }
        let [axial, angle, z] = to;
        let length = self.previous.map_or(0., |prev| {
            let rotation = if axis_is_b(self.blank.axis) {
                prev[1] - angle
            } else {
                angle - prev[1]
            };
            (axial - prev[0])
                .hypot(z - prev[2] - self.offset * rotation)
                .hypot((z + prev[2]) * 0.5 * rotation)
        });
        if self.previous.is_some() && length <= 1e-10 {
            return Ok(());
        }
        let [x, y, zc] = self.blank.center;
        self.program.push(Step::Rotary {
            to: self.blank.point(axial, self.offset, z),
            angle: angle.to_degrees(),
            axis: self.blank.axis,
            center: Point3::new(x, y, zc),
            feed,
            length,
            tag: Tag::new(self.id, kind),
        });
        self.previous = Some(to);
        Ok(())
    }
}

/// A full circle at each end and continuous axial advance in between.
fn spiral(axial: [f64; 2], pitch: f64) -> Result<Vec<[f64; 2]>, String> {
    let turns = count((axial[1] - axial[0]).abs(), pitch)?;
    Ok(vec![
        [axial[0], 0.],
        [axial[0], TAU],
        [axial[1], (turns + 1) as f64 * TAU],
        [axial[1], (turns + 2) as f64 * TAU],
    ])
}

fn count(span: f64, step: f64) -> Result<usize, String> {
    let count = (span.abs() / step).ceil();
    if !step.is_finite() || step <= 0. || !count.is_finite() || count > MOTION_BUDGET as f64 {
        Err("Rotary machining requires positive steps within its calculation budget".into())
    } else {
        Ok((count as usize).max(1))
    }
}

fn samples_between(a: [f64; 2], b: [f64; 2], axial: f64, angle: f64) -> Result<usize, String> {
    Ok(count(b[0] - a[0], axial)?.max(count(b[1] - a[1], angle)?))
}

fn interpolate(a: [f64; 2], b: [f64; 2], t: f64) -> [f64; 2] {
    [a[0] + (b[0] - a[0]) * t, a[1] + (b[1] - a[1]) * t]
}

fn finish(
    surface: &Surface,
    output: &mut Output,
    params: cam_model::ParallelParams,
    axial: [f64; 2],
) -> Result<(), String> {
    let RotaryFinishing {
        style,
        angular_stepover,
        angular_limits,
        ..
    } = params.rotary.unwrap();
    if style == RotaryFinishStyle::Spiral && angular_limits.is_some() {
        return Err("Spiral requires a full turn".into());
    }
    let phase = params
        .scallop_start
        .filter(|_| params.scallop && angular_limits.is_none())
        .map_or(0., |xy| surface.preferred_angle(xy, surface.blank.radius));
    let angles = angular_limits.unwrap_or([0., 360.]);
    RotaryFinishing::validate_angular_limits(angles)?;
    let [start, end] = angles;
    let span = end - start;
    let start = start.to_radians() + phase;
    let end = start + span.to_radians();
    let tolerance = params.tolerance;
    if !tolerance.is_finite() || tolerance <= 0. {
        return Err("Rotary finishing tolerance must be positive".into());
    }
    let paths = match style {
        RotaryFinishStyle::Spiral => vec![spiral(axial, params.stepover)?
            .into_iter()
            .map(|[u, angle]| [u, angle + phase])
            .collect()],
        RotaryFinishStyle::Line => {
            if angular_stepover > 360. {
                return Err("Rotary Line stepover cannot exceed 360 degrees".into());
            }
            let count = count(span, angular_stepover)?;
            if count > PASS_BUDGET {
                return Err(
                    "Rotary finishing has too many passes; increase the angular stepover".into(),
                );
            }
            let passes = count + usize::from(span.abs() < 360. - 1e-7);
            (0..passes)
                .map(|i| {
                    let angle = start + (end - start) * i as f64 / count as f64;
                    let [a, b] = if params.both_ways && i % 2 == 1 {
                        [axial[1], axial[0]]
                    } else {
                        axial
                    };
                    vec![[a, angle], [b, angle]]
                })
                .collect()
        }
        RotaryFinishStyle::Circular => {
            let count = count(axial[1] - axial[0], params.stepover)?;
            if count > PASS_BUDGET {
                return Err("Rotary finishing has too many passes; increase the stepover".into());
            }
            (0..=count)
                .map(|i| {
                    let u = axial[0] + (axial[1] - axial[0]) * i as f64 / count as f64;
                    vec![[u, start], [u, end]]
                })
                .collect()
        }
    };
    // Modest axial and angular seed blocks resolve features before adaptive
    // subdivision. Work in bounded batches to preserve output order and memory.
    for batch in paths.chunks(32) {
        let results: Vec<_> = batch
            .par_iter()
            .map(|path| fit_finish(surface, path, tolerance))
            .collect();
        for result in results {
            for path in result? {
                output.path(surface, &compact_finish(&path, tolerance), axial)?;
            }
        }
    }
    output.finish_path(surface, axial)
}

/// Join certified blocks when the replacement chord stays above the original
/// and follows the same axial/angle trajectory. A small lift absorbs the
/// difference between conservative neighbors without another mesh query.
fn compact_finish(path: &[[f64; 3]], tolerance: f64) -> Vec<[f64; 3]> {
    let Some(&first) = path.first() else {
        return Vec::new();
    };
    let lift = tolerance * 0.125;
    let raised = |[u, a, z]: [f64; 3]| [u, a, z + lift];
    let mut compact = vec![raised(first)];
    let mut start = 0;
    while start + 1 < path.len() {
        let a = path[start];
        let limit = (start + 64).min(path.len() - 1);
        let end = (start + 2..=limit)
            .rev()
            .find(|&end| {
                let b = path[end];
                let delta = [b[0] - a[0], b[1] - a[1]];
                if delta[1].abs() > 3_f64.to_radians() + 1e-10 {
                    return false;
                }
                let driver = usize::from(delta[1].abs() > delta[0].abs());
                if delta[driver].abs() < 1e-12 {
                    return false;
                }
                path[start + 1..end].iter().all(|p| {
                    let t = (p[driver] - a[driver]) / delta[driver];
                    let cross = 1 - driver;
                    let height = a[2] + t * (b[2] - a[2]) + lift;
                    (0. ..=1.).contains(&t)
                        && (p[cross] - a[cross] - t * delta[cross]).abs() < 1e-9
                        && height + 1e-10 >= p[2]
                        && height <= p[2] + 2. * lift
                })
            })
            .unwrap_or(start + 1);
        compact.push(raised(path[end]));
        start = end;
    }
    compact
}

fn fit_finish(
    surface: &Surface,
    path: &[[f64; 2]],
    tolerance: f64,
) -> Result<Vec<Vec<[f64; 3]>>, String> {
    let mut chains = Vec::new();
    let mut points = Vec::<[f64; 3]>::new();
    let mut budget = 0;
    for pair in path.windows(2) {
        let [a, b] = [pair[0], pair[1]];
        let count = samples_between(a, b, 0.5, 3_f64.to_radians())?;
        let mut first = a;
        let mut first_z = surface.finish_height(a, tolerance);
        for i in 1..=count {
            let last = interpolate(a, b, i as f64 / count as f64);
            let last_z = surface.finish_height(last, tolerance);
            fit_segment(
                surface,
                tolerance,
                (first, first_z),
                (last, last_z),
                0,
                &mut budget,
                &mut points,
                &mut chains,
            )?;
            first = last;
            first_z = last_z;
        }
    }
    if !points.is_empty() {
        chains.push(points);
    }
    Ok(chains)
}

#[allow(clippy::too_many_arguments)]
fn fit_segment(
    surface: &Surface,
    tolerance: f64,
    (a, za): ([f64; 2], Option<f64>),
    (b, zb): ([f64; 2], Option<f64>),
    depth: usize,
    budget: &mut usize,
    points: &mut Vec<[f64; 3]>,
    chains: &mut Vec<Vec<[f64; 3]>>,
) -> Result<(), String> {
    *budget += 1;
    if *budget >= MOTION_BUDGET || surface.cancel.is_cancelled() {
        return Err("Rotary surface calculation exceeded its budget or was cancelled".into());
    }
    let mid = interpolate(a, b, 0.5);
    let half_axial = (b[0] - a[0]).abs() * 0.5;
    let half_angle = (b[1] - a[1]).abs() * 0.5;
    let zm = surface.finish_height(mid, tolerance);
    let span = half_axial.hypot(half_angle * surface.contact.max_radius);
    let bounds = za.zip(zb).zip(zm).and_then(|((za, zb), zm)| {
        surface
            .height(mid, half_axial, half_angle)
            .map(|upper| (za.min(zb).min(zm), upper.max(za).max(zb)))
    });
    let accepted = bounds.filter(|(lower, upper)| {
        (upper - lower <= tolerance || depth >= 10)
            && surface
                .cutting
                .is_none_or(|limits| *upper <= limits.top + tolerance)
    });
    if let Some((_, z)) = accepted {
        if let Some(last) = points.last_mut() {
            last[2] = last[2].max(z);
        } else {
            points.push([a[0], a[1], z]);
        }
        points.push([b[0], b[1], z]);
    } else if depth < 10
        && (bounds.is_some() || (za.is_some() || zb.is_some() || zm.is_some()) || span > 0.1)
    {
        fit_segment(
            surface,
            tolerance,
            (a, za),
            (mid, zm),
            depth + 1,
            budget,
            points,
            chains,
        )?;
        fit_segment(
            surface,
            tolerance,
            (mid, zm),
            (b, zb),
            depth + 1,
            budget,
            points,
            chains,
        )?;
    } else if !points.is_empty() {
        chains.push(std::mem::take(points));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use cam_model::{
        AdaptiveEntry, AdaptiveParams, ParallelParams, ParallelTransition, RotaryRoughStyle,
        RotaryRoughing, ScallopRetraction, Tool, ToolKind,
    };

    fn test_case(cancel: &CancelToken) -> (Surface<'_>, Output) {
        let sections = [(-5., 5.), (0., 5.), (5., 3.)];
        let mut mesh = Vec::new();
        for pair in sections.windows(2) {
            for i in 0..64 {
                let vertex = |(u, r): (f64, f64), i| {
                    let (s, c) = (TAU * i as f64 / 64.).sin_cos();
                    [u, r * c, r * s]
                };
                let a = vertex(pair[0], i);
                let b = vertex(pair[1], i);
                let c = vertex(pair[1], i + 1);
                let d = vertex(pair[0], i + 1);
                mesh.extend([[a, b, d], [b, c, d]]);
            }
        }
        let blank = Blank {
            axis: RotaryAxis::B,
            center: [2., 0., 1.],
            radius: 7.,
            axial: [-5., 5.],
            fixture_radius: 0.,
            clearance_gap: 2.,
        };
        let tool = Tool {
            diameter: 2.,
            length: 10.,
            kind: ToolKind::EndMill,
            ..Default::default()
        };
        let surface = Surface {
            contact: Contact::new(mesh, 0.0025, cancel).unwrap(),
            selected: None,
            cutter: Cutter::new(&tool, StockToLeave::default()).unwrap(),
            cutter_diameter: tool.diameter,
            blank,
            offset: 0.,
            cancel,
            cutting: None,
        };
        let output = Output {
            blank,
            offset: 0.,
            clearance: 9.,
            retract: 8.,
            air: 7.1,
            feed: 200.,
            plunge: 80.,
            id: 8,
            program: Program::new(),
            previous: None,
            outgoing: None,
            linking: Linking::parallel(ParallelParams {
                retraction: ScallopRetraction::Full,
                transition: ParallelTransition::NoContact,
                ..Default::default()
            })
            .unwrap(),
        };
        (surface, output)
    }

    fn assert_swept_clear(surface: &Surface, program: &Program) -> usize {
        program.validate().unwrap();
        let mut previous = None;
        let mut cuts = 0;
        for step in program.steps() {
            if let Step::Rotary { to, angle, tag, .. } = step {
                let to = [to.y, angle.to_radians(), to.z - surface.blank.center[2]];
                if tag.kind == MoveKind::Cutting {
                    cuts += 1;
                    let a: [f64; 3] = previous.unwrap();
                    for i in 0..=4 {
                        let t = f64::from(i) / 4.;
                        let p = interpolate([a[0], a[1]], [to[0], to[1]], t);
                        let floor = surface.height(p, 0., 0.).unwrap_or(0.);
                        let z = a[2] + t * (to[2] - a[2]);
                        assert!(z + 1e-8 >= floor, "gouge between poses at {p:?}");
                    }
                }
                previous = Some(to);
            }
        }
        cuts
    }

    #[test]
    fn finishing_styles_follow_the_part_and_use_distinct_rotary_motion() {
        let cancel = CancelToken::new();
        for style in [
            RotaryFinishStyle::Line,
            RotaryFinishStyle::Circular,
            RotaryFinishStyle::Spiral,
        ] {
            let (surface, mut output) = test_case(&cancel);
            let rotary = RotaryFinishing {
                style,
                angular_stepover: 30.,
                angular_limits: (style != RotaryFinishStyle::Spiral).then_some([350., 395.]),
                ..Default::default()
            };
            let params = ParallelParams {
                rotary: Some(rotary),
                stepover: 2.,
                tolerance: 0.05,
                ..Default::default()
            };
            finish(&surface, &mut output, params, [-5., 5.]).unwrap();
            assert!(assert_swept_clear(&surface, &output.program) > 0);
            let mut last = None;
            let mut combined = false;
            let mut extent = [f64::INFINITY, f64::NEG_INFINITY];
            for step in output.program.steps() {
                if let Step::Rotary { to, angle, tag, .. } = step {
                    if tag.kind == MoveKind::Cutting {
                        let (u, a): (f64, f64) = last.unwrap();
                        extent[0] = extent[0].min(u).min(to.y);
                        extent[1] = extent[1].max(u).max(to.y);
                        let axial = (to.y - u).abs() > 1e-7;
                        let rotary = (angle - a).abs() > 1e-7;
                        match style {
                            RotaryFinishStyle::Line => assert!(axial && !rotary),
                            RotaryFinishStyle::Circular => assert!(rotary && !axial),
                            RotaryFinishStyle::Spiral => combined |= axial && rotary,
                        }
                        if style != RotaryFinishStyle::Spiral {
                            let angle = if angle.rem_euclid(360.) < 180. {
                                angle.rem_euclid(360.) + 360.
                            } else {
                                angle.rem_euclid(360.)
                            };
                            assert!((349.999..=395.001).contains(&angle));
                        }
                    }
                    last = Some((to.y, *angle));
                }
            }
            if style == RotaryFinishStyle::Spiral {
                assert!(combined);
            }
            assert!(extent[0] <= -4.9 && extent[1] >= 4.9);
        }
    }

    #[test]
    fn roughing_stays_in_certified_concentric_layers_across_the_seam() {
        let cancel = CancelToken::new();
        for style in [RotaryRoughStyle::Offset, RotaryRoughStyle::OffsetAndSpiral] {
            let (surface, mut output) = test_case(&cancel);
            let params = AdaptiveParams {
                rotary: Some(RotaryRoughing {
                    style,
                    inner_radius: Some(4.),
                    ..Default::default()
                }),
                stepdown: 0.75,
                optimal_load: 0.75,
                ..Default::default()
            };
            output.linking = Linking::adaptive(params, Default::default()).unwrap();
            roughing::passes(&surface, &mut output, params, [-5., 5.], false).unwrap();
            assert!(assert_swept_clear(&surface, &output.program) > 100);
            let mut levels = Vec::<f64>::new();
            for step in output.program.steps() {
                if let Step::Rotary { to, tag, .. } = step {
                    if tag.kind == MoveKind::Cutting {
                        let radius = to.z - surface.blank.center[2];
                        assert!((4. - 1e-8..7.).contains(&radius));
                        if levels
                            .last()
                            .is_none_or(|last| (last - radius).abs() > 1e-8)
                        {
                            levels.push(radius);
                        }
                    }
                }
            }
            assert!(levels.len() >= 3);
            assert!(levels
                .windows(2)
                .all(|p| p[0] > p[1] && p[0] - p[1] <= 0.75 + 1e-8));
        }
    }

    #[test]
    fn configured_height_planes_limit_rotary_roughing_and_finishing() {
        let cancel = CancelToken::new();
        let (mut surface, mut output) = test_case(&cancel);
        surface.cutting = Some(CuttingHeights {
            top: 6.5,
            bottom: 5.5,
        });
        let params = AdaptiveParams {
            rotary: Some(RotaryRoughing::default()),
            stepdown: 0.75,
            optimal_load: 0.75,
            ..Default::default()
        };
        let feeds = cam_model::EntryFeeds {
            ramp: Some(65.),
            ..Default::default()
        };
        output.linking = Linking::adaptive(params, feeds).unwrap();
        roughing::passes(&surface, &mut output, params, [-5., 5.], false).unwrap();
        assert!(output.program.steps().iter().any(|step| matches!(
            step,
            Step::Rotary { feed: Some(65.), tag, .. } if tag.kind == MoveKind::LeadIn
        )));
        let cutting_range = |output: &Output| {
            output.program.steps().iter().fold(
                [f64::INFINITY, f64::NEG_INFINITY],
                |[min, max], step| match step {
                    Step::Rotary { to, tag, .. } if tag.kind == MoveKind::Cutting => {
                        let z = to.z - surface.blank.center[2];
                        [min.min(z), max.max(z)]
                    }
                    _ => [min, max],
                },
            )
        };
        assert_eq!(cutting_range(&output), [5.5, 5.75]);

        let (_, mut output) = test_case(&cancel);
        let params = ParallelParams {
            rotary: Some(RotaryFinishing {
                angular_stepover: 15.,
                angular_limits: Some([0., 30.]),
                ..Default::default()
            }),
            ..Default::default()
        };
        finish(&surface, &mut output, params, [-5., 5.]).unwrap();
        let [lowest, highest] = cutting_range(&output);
        assert!(lowest >= 5.5 && highest < 5.6, "{lowest} to {highest}");
        let safety: Vec<_> = output
            .program
            .steps()
            .iter()
            .filter_map(|step| match step {
                Step::Rotary {
                    to,
                    tag,
                    feed: None,
                    ..
                } if matches!(tag.kind, MoveKind::Retract | MoveKind::Traverse) => {
                    Some(to.z - surface.blank.center[2])
                }
                _ => None,
            })
            .collect();
        assert_eq!(safety.first(), Some(&9.));
        assert!(safety.contains(&8.));
        assert_eq!(safety.last(), Some(&9.));
    }

    #[test]
    fn parallel_linking_uses_contact_and_safe_distance_settings() {
        use ParallelTransition::{NoContact, StraightLine};
        let cancel = CancelToken::new();
        for transition in [StraightLine, NoContact] {
            let (surface, mut output) = test_case(&cancel);
            output.linking = Linking::parallel(ParallelParams {
                transition,
                safe_distance: 0.25,
                ..Default::default()
            })
            .unwrap();
            let axial = [-5., 5.];
            output
                .path(&surface, &[[1., 0., 6.], [2., 0., 6.]], axial)
                .unwrap();
            let start = output.program.len();
            output
                .path(&surface, &[[2., 0.05, 6.], [1., 0.05, 6.]], axial)
                .unwrap();
            let Step::Rotary { to, tag, .. } = &output.program.steps()[start] else {
                panic!("expected rotary transition");
            };
            if transition == StraightLine {
                assert_eq!(tag.kind, MoveKind::Cutting);
                assert_eq!(to.z, 7.);
            } else {
                assert_eq!(tag.kind, MoveKind::Retract);
                assert!((to.z - 8.26).abs() < 1e-8, "{to:?}");
            }
        }
    }

    #[test]
    fn straight_roughing_entry_plunges_at_fixed_angle_and_axial_position() {
        let cancel = CancelToken::new();
        for entry in [AdaptiveEntry::Straight, AdaptiveEntry::Helical] {
            let (surface, mut output) = test_case(&cancel);
            output.linking = Linking::adaptive(
                AdaptiveParams {
                    rotary: Some(RotaryRoughing {
                        entry,
                        ..Default::default()
                    }),
                    lead_in_radius: 0.,
                    ..Default::default()
                },
                cam_model::EntryFeeds {
                    ramp: Some(55.),
                    ..Default::default()
                },
            )
            .unwrap();
            output
                .path(&surface, &[[1., 0.1, 6.], [2., 0.1, 6.]], [-5., 5.])
                .unwrap();
            let steps = output.program.steps();
            let first_feed = steps
                .iter()
                .position(|step| matches!(step, Step::Rotary { feed: Some(_), .. }))
                .unwrap();
            let Step::Rotary {
                to,
                angle,
                feed,
                tag,
                ..
            } = &steps[first_feed]
            else {
                unreachable!()
            };
            if entry == AdaptiveEntry::Straight {
                let Step::Rotary {
                    to: from,
                    angle: previous,
                    ..
                } = &steps[first_feed - 1]
                else {
                    unreachable!()
                };
                assert_eq!((*angle, to.x, to.y), (*previous, from.x, from.y));
                assert!(to.z < from.z);
                assert_eq!(*feed, Some(output.plunge));
                assert_eq!(tag.kind, MoveKind::Plunge);
            } else {
                assert_eq!(*feed, Some(55.));
                assert_eq!(tag.kind, MoveKind::LeadIn);
            }
        }
    }

    #[test]
    fn roughing_retraction_policies_respect_uncut_stock_and_reuse_a_cleared_link() {
        let cancel = CancelToken::new();
        for (retraction, expected_retract) in [
            (ScallopRetraction::Full, 8.),
            (ScallopRetraction::Minimum, 7.21),
            (ScallopRetraction::Shortest, 6.2),
        ] {
            let (surface, mut output) = test_case(&cancel);
            output.linking = Linking::adaptive(
                AdaptiveParams {
                    rotary: Some(RotaryRoughing {
                        entry: AdaptiveEntry::Straight,
                        retraction,
                        ..Default::default()
                    }),
                    lead_in_radius: 0.,
                    lead_out_radius: 0.,
                    lift_height: 0.2,
                    ..Default::default()
                },
                Default::default(),
            )
            .unwrap();
            let axial = [-5., 5.];
            output
                .path(&surface, &[[1., 0., 6.], [2., 0.05, 6.]], axial)
                .unwrap();
            let before = output.program.len();
            output
                .path(&surface, &[[1.8, 0.04, 6.], [2., 0.04, 6.]], axial)
                .unwrap();
            let retract = |index: usize| {
                let Step::Rotary {
                    to,
                    tag,
                    feed: None,
                    ..
                } = &output.program.steps()[index]
                else {
                    panic!("expected a rotary retract");
                };
                assert_eq!(tag.kind, MoveKind::Retract);
                to.z - surface.blank.center[2]
            };
            assert!((retract(before) - expected_retract).abs() < 1e-8);

            let before = output.program.len();
            output
                .path(&surface, &[[2., 0.08, 6.], [1., 0.08, 6.]], axial)
                .unwrap();
            let Step::Rotary { to, tag, .. } = &output.program.steps()[before] else {
                panic!("expected a rotary retract");
            };
            assert_eq!(tag.kind, MoveKind::Retract);
            assert!(to.z - surface.blank.center[2] >= surface.blank.radius);
            output.program.validate().unwrap();
        }
    }
}
