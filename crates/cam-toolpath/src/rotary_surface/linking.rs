use super::{count, interpolate, Output, Surface, MIN_RADIUS};
use cam_cldata::MoveKind;
use cam_geo::Point;
use cam_model::{
    AdaptiveEntry, AdaptiveParams, EntryFeeds, Lead, ParallelParams, ParallelTransition, Plunge,
    ScallopRetraction,
};
use std::f64::consts::{FRAC_PI_2, TAU};

#[derive(Clone, Copy)]
pub(super) enum Linking {
    Adaptive(AdaptiveParams, EntryFeeds),
    Parallel(ParallelParams),
}

type Pose = [f64; 3];
const ANGLE_STEP: f64 = 3. * std::f64::consts::PI / 180.;

impl Linking {
    pub(super) fn adaptive(params: AdaptiveParams, feeds: EntryFeeds) -> Result<Self, String> {
        feeds.validate()?;
        if params.rotary.is_none() {
            return Err("Rotary roughing settings are missing".into());
        }
        if [
            params.lift_height,
            params.lead_in_radius,
            params.lead_out_radius,
        ]
        .into_iter()
        .chain(params.ramp_clearance)
        .any(|v| !v.is_finite() || v < 0.)
            || !params.fine_stepdown.is_finite()
            || params.fine_stepdown <= 0.
            || [params.start, params.end]
                .into_iter()
                .flatten()
                .flatten()
                .any(|v| !v.is_finite())
        {
            return Err("Rotary Adaptive requires finite, nonnegative linking distances and a positive fine stepdown".into());
        }
        Ok(Self::Adaptive(params, feeds))
    }

    pub(super) fn parallel(params: ParallelParams) -> Result<Self, String> {
        if !params.safe_distance.is_finite() || params.safe_distance < 0. {
            return Err("Parallel safe distance must be finite and nonnegative".into());
        }
        if params.scallop
            && params
                .scallop_start
                .is_some_and(|p| p.iter().any(|v| !v.is_finite()))
        {
            return Err("Parallel lead-in position must be finite".into());
        }
        Ok(Self::Parallel(params))
    }
}

impl Output {
    pub(super) fn path(
        &mut self,
        surface: &Surface,
        points: &[Pose],
        axial: [f64; 2],
    ) -> Result<(), String> {
        if points.len() < 2 {
            return Ok(());
        }
        let shift = self
            .previous
            .map_or(0., |p| ((p[1] - points[0][1]) / TAU).round() * TAU);
        let shifted = |[u, angle, z]: Pose| [u, angle + shift, z];
        let start = shifted(points[0]);
        let next = shifted(points[1]);
        match self.linking {
            Linking::Adaptive(params, feeds) => {
                self.adaptive_entry(surface, axial, [start, next], params, feeds)?;
            }
            Linking::Parallel(params) => {
                if !self.parallel_link(surface, axial, start, next, params)? {
                    self.approach(start, start[2], None)?;
                    self.move_to(start, Some(self.plunge), MoveKind::Plunge)?;
                }
            }
        }
        for &point in &points[1..] {
            self.move_to(shifted(point), Some(self.feed), MoveKind::Cutting)?;
        }
        self.outgoing = Some(shifted(points[points.len() - 2]));
        Ok(())
    }

    /// At fixed angle and axial position, descending to the air envelope
    /// clears the entire cutter. Every rapid that changes position stays at
    /// the rotary retract plane or above.
    fn approach(
        &mut self,
        to: Pose,
        entry_z: f64,
        local_height: Option<f64>,
    ) -> Result<(), String> {
        if let Some((from, z)) = self.previous.zip(local_height) {
            return self.raised_traverse(from, to, z);
        }
        let travel = if let Some([u, angle, _]) = self.previous {
            self.move_to([u, angle, self.retract], None, MoveKind::Retract)?;
            self.retract
        } else {
            self.clearance
        };
        let [u, angle, _] = to;
        self.move_to([u, angle, travel], None, MoveKind::Traverse)?;
        self.move_to(
            [u, angle, entry_z.max(self.air).min(travel)],
            None,
            MoveKind::Link,
        )
    }

    fn raised_traverse(&mut self, from: Pose, to: Pose, z: f64) -> Result<(), String> {
        let [u, angle, _] = from;
        self.move_to([u, angle, z], None, MoveKind::Retract)?;
        self.follow(
            &[[u, angle, z], [to[0], to[1], z]],
            self.feed,
            MoveKind::Link,
        )
    }

    fn parallel_link(
        &mut self,
        surface: &Surface,
        axial: [f64; 2],
        to: Pose,
        next: Pose,
        params: ParallelParams,
    ) -> Result<bool, String> {
        let Some(from) = self.previous else {
            return Ok(false);
        };
        let policy = params.retraction_policy();
        let radius = from[2].max(to[2]).hypot(self.offset);
        if !surface.nearby(from, to) {
            return Ok(false);
        }
        let transition = if params.scallop {
            if policy == ScallopRetraction::Shortest {
                ParallelTransition::ShortestPath
            } else {
                ParallelTransition::NoContact
            }
        } else {
            params.transition
        };
        let certified = |path: &[Pose]| {
            within_sector(path, params.rotary.and_then(|rotary| rotary.angular_limits))
                && surface.certifies(path, axial)
        };
        let adjacent_turn = params.both_ways
            && !params.scallop
            && self.outgoing.is_some_and(|p| {
                (from[0] - p[0]) * (next[0] - to[0])
                    + (from[1] - p[1]) * (next[1] - to[1]) * radius * radius
                    < 0.
            });
        // Cut links use the full-surface domain. A face subset can have
        // disconnected boundaries even when the underlying solid is clear.
        if surface.selected.is_none()
            && transition != ParallelTransition::NoContact
            && (adjacent_turn || policy == ScallopRetraction::Shortest)
        {
            if transition == ParallelTransition::Smooth {
                if let Some(previous) = self.outgoing {
                    let path = smooth_turn(previous, from, to, next, radius);
                    if certified(&path) {
                        self.follow(&path, self.feed, MoveKind::Cutting)?;
                        return Ok(true);
                    }
                }
            }
            if certified(&[from, to]) {
                self.follow(&[from, to], self.feed, MoveKind::Cutting)?;
                return Ok(true);
            }
            if transition == ParallelTransition::ShortestPath {
                let length = |path: &[Pose; 3]| {
                    path.windows(2)
                        .map(|pair| {
                            (pair[1][0] - pair[0][0])
                                .hypot((pair[1][1] - pair[0][1]) * radius)
                                .hypot(pair[1][2] - pair[0][2])
                        })
                        .sum::<f64>()
                };
                let path = [[from[0], to[1], to[2]], [to[0], from[1], from[2]]]
                    .into_iter()
                    .map(|middle| [from, middle, to])
                    .filter(|path| certified(path))
                    .min_by(|a, b| length(a).total_cmp(&length(b)));
                if let Some(path) = path {
                    self.follow(&path, self.feed, MoveKind::Cutting)?;
                    return Ok(true);
                }
            }
        }
        if policy == ScallopRetraction::Full {
            return Ok(false);
        }
        // A noncutting link must also clear the unmachined blank. The model
        // envelope can still lower the move when it or a fixture sets clearance.
        let z = surface.travel_floor(from, to) + params.safe_distance;
        if z >= self.retract {
            return Ok(false);
        }
        self.raised_traverse(from, to, z)?;
        self.move_to(to, Some(self.plunge), MoveKind::Plunge)?;
        Ok(true)
    }

    fn adaptive_entry(
        &mut self,
        surface: &Surface,
        axial: [f64; 2],
        [start, next]: [Pose; 2],
        params: AdaptiveParams,
        feeds: EntryFeeds,
    ) -> Result<(), String> {
        let rotary = params.rotary.unwrap();
        if rotary.retraction == ScallopRetraction::Shortest
            && self.reuse_cleared_link(surface, axial, start, params.lift_height)?
        {
            return Ok(());
        }
        self.adaptive_exit(surface, axial, params, feeds)?;
        let lead = self.adaptive_lead(surface, axial, start, next, params.lead_in_radius, true);
        let entry = lead.first().copied().unwrap_or(start);
        let helical = rotary.entry == AdaptiveEntry::Helical;
        let ramp_clearance = if helical {
            params
                .ramp_clearance
                .unwrap_or_else(|| Plunge::default_ramp_clearance(params.stepdown, 0.))
        } else {
            0.
        };
        let approach_z = entry[2] + ramp_clearance;
        // A lower transfer follows a checked feed path over the raw blank.
        // The feed keeps its axial and rotary movements synchronized.
        let local_height = self
            .previous
            .filter(|&from| {
                rotary.retraction != ScallopRetraction::Full && surface.nearby(from, entry)
            })
            .map(|from| (surface.travel_floor(from, entry) + params.lift_height).max(approach_z))
            .filter(|&z| z < self.retract);
        let ramp_top = local_height.unwrap_or_else(|| {
            self.air.max(approach_z).min(if self.previous.is_some() {
                self.retract
            } else {
                self.clearance
            })
        });
        self.approach(entry, approach_z, local_height)?;
        if let Some(helix) = helical
            .then(|| helix(surface, axial, entry, ramp_top, params))
            .flatten()
        {
            self.follow(&helix, feeds.ramp(self.feed), MoveKind::LeadIn)?;
        } else {
            self.move_to(entry, Some(self.plunge), MoveKind::Plunge)?;
        }
        self.follow(&lead, feeds.lead_in(self.feed), MoveKind::LeadIn)
    }

    fn reuse_cleared_link(
        &mut self,
        surface: &Surface,
        axial: [f64; 2],
        to: Pose,
        lift: f64,
    ) -> Result<bool, String> {
        let Some(from) = self.previous else {
            return Ok(false);
        };
        let delta = [to[0] - from[0], to[1] - from[1]];
        let z = (from[2].max(to[2]) + lift).min(self.retract);
        if delta.iter().all(|v| v.abs() < 1e-10) {
            self.move_to([from[0], from[1], z], None, MoveKind::Retract)?;
        } else {
            // Retrace the end of the last cut at or above the height it opened.
            // A model-only check would allow links through uncut roughing stock.
            let Some(tail) = self.outgoing.filter(|tail| tail[2] == from[2]) else {
                return Ok(false);
            };
            let span = [tail[0] - from[0], tail[1] - from[1]];
            let axis = usize::from(span[1].abs() > span[0].abs());
            let t = delta[axis] / span[axis];
            if !(0. ..=1.).contains(&t)
                || (delta[1 - axis] - t * span[1 - axis]).abs() > 1e-10
                || !surface.certifies(&[[from[0], from[1], z], [to[0], to[1], z]], axial)
            {
                return Ok(false);
            }
            self.raised_traverse(from, to, z)?;
        }
        self.move_to(to, Some(self.plunge), MoveKind::Plunge)?;
        Ok(true)
    }

    fn adaptive_exit(
        &mut self,
        surface: &Surface,
        axial: [f64; 2],
        params: AdaptiveParams,
        feeds: EntryFeeds,
    ) -> Result<(), String> {
        if let Some((end, previous)) = self.previous.zip(self.outgoing) {
            let lead =
                self.adaptive_lead(surface, axial, end, previous, params.lead_out_radius, false);
            self.follow(&lead, feeds.lead_out(self.feed), MoveKind::LeadOut)?;
        }
        Ok(())
    }

    pub(super) fn finish_path(&mut self, surface: &Surface, axial: [f64; 2]) -> Result<(), String> {
        if let Linking::Adaptive(params, feeds) = self.linking {
            self.adaptive_exit(surface, axial, params, feeds)?;
        }
        if let Some([u, angle, _]) = self.previous {
            self.move_to([u, angle, self.clearance], None, MoveKind::Retract)?;
        }
        Ok(())
    }

    fn adaptive_lead(
        &self,
        surface: &Surface,
        axial: [f64; 2],
        on: Pose,
        neighbor: Pose,
        radius: f64,
        entering: bool,
    ) -> Vec<Pose> {
        let scale = on[2].hypot(self.offset);
        let direction = if entering { 1. } else { -1. };
        let du = (neighbor[0] - on[0]) * direction;
        let dv = (neighbor[1] - on[1]) * scale * direction;
        let length = du.hypot(dv);
        if radius == 0. || length < 1e-9 {
            return Vec::new();
        }
        let tan = (du / length, dv / length);
        let point = Point::new(0., 0.);
        let lead = Lead::Arc { radius };
        let count = crate::leads::arc_lead_density(radius, FRAC_PI_2, 0.01);
        for side in [1., -1.] {
            let normal = (-side * tan.1, side * tan.0);
            let off = if entering {
                crate::leads::lead_start_point(point, tan, normal, lead)
            } else {
                crate::leads::lead_end_point(point, tan, normal, lead)
            };
            let mut path: Vec<_> = crate::leads::lead_samples_n(point, off, normal, lead, count)
                .into_iter()
                .map(|p| [on[0] + p.x, on[1] + p.y / scale, on[2]])
                .collect();
            if surface.certifies(&path, axial) {
                if entering {
                    path.reverse();
                }
                return path;
            }
        }
        Vec::new()
    }

    fn follow(&mut self, points: &[Pose], feed: f64, kind: MoveKind) -> Result<(), String> {
        for pair in points.windows(2) {
            let [a, b] = [pair[0], pair[1]];
            let segments = count(b[1] - a[1], ANGLE_STEP)?;
            for i in 1..=segments {
                self.move_to(lerp(a, b, i as f64 / segments as f64), Some(feed), kind)?;
            }
        }
        Ok(())
    }
}

impl Surface<'_> {
    fn nearby(&self, from: Pose, to: Pose) -> bool {
        let radius = from[2].max(to[2]).hypot(self.offset);
        (to[0] - from[0]).hypot((to[1] - from[1]) * radius) <= 8. * self.cutter_diameter
    }

    fn certifies(&self, path: &[Pose], [a, b]: [f64; 2]) -> bool {
        path.iter().all(|p| (a.min(b)..=a.max(b)).contains(&p[0]))
            && path
                .windows(2)
                .all(|pair| self.certifies_segment(pair[0], pair[1], 0))
    }

    fn certifies_segment(&self, from: Pose, to: Pose, depth: u8) -> bool {
        if self.cancel.is_cancelled() {
            return false;
        }
        let angle = (to[1] - from[1]).abs();
        if from[2].min(to[2]) < self.blank.fixture_radius + 1e-6 {
            return false;
        }
        if angle <= 2. * ANGLE_STEP && from[2].min(to[2]) >= self.swept_floor(from, to) {
            return true;
        }
        let mid = lerp(from, to, 0.5);
        depth < 5
            && self.certifies_segment(from, mid, depth + 1)
            && self.certifies_segment(mid, to, depth + 1)
    }

    fn swept_floor(&self, from: Pose, to: Pose) -> f64 {
        self.height(
            interpolate([from[0], from[1]], [to[0], to[1]], 0.5),
            (to[0] - from[0]).abs() * 0.5,
            (to[1] - from[1]).abs() * 0.5,
        )
        .unwrap_or(0.)
    }

    fn travel_floor(&self, from: Pose, to: Pose) -> f64 {
        let reach = self.cutter.reach();
        let [first, last] = self.blank.axial;
        let stock = if from[0].min(to[0]) - reach <= last && from[0].max(to[0]) + reach >= first {
            self.blank.radius
        } else {
            0.
        };
        let samples = ((to[1] - from[1]).abs() / ANGLE_STEP).ceil().max(1.) as usize;
        (0..samples)
            .map(|i| {
                self.swept_floor(
                    lerp(from, to, i as f64 / samples as f64),
                    lerp(from, to, (i + 1) as f64 / samples as f64),
                )
            })
            .fold(
                from[2].max(to[2]).max(stock).max(self.blank.fixture_radius),
                f64::max,
            )
            + 0.01
    }
}

fn lerp(from: Pose, to: Pose, t: f64) -> Pose {
    std::array::from_fn(|i| from[i] + (to[i] - from[i]) * t)
}

fn within_sector(path: &[Pose], limits: Option<[f64; 2]>) -> bool {
    let Some([a, b]) = limits else {
        return true;
    };
    let low = a.min(b).to_radians();
    let high = a.max(b).to_radians();
    if high - low >= TAU - 1e-9 {
        return true;
    }
    let [min, max] = path
        .iter()
        .fold([f64::INFINITY, f64::NEG_INFINITY], |[min, max], p| {
            [min.min(p[1]), max.max(p[1])]
        });
    let shift = ((min - low + 1e-9) / TAU).floor() * TAU;
    max <= high + shift + 1e-9
}

fn smooth_turn(previous: Pose, from: Pose, to: Pose, next: Pose, radius: f64) -> [Pose; 17] {
    let distance = |a: Pose, b: Pose| (a[0] - b[0]).hypot((a[1] - b[1]) * radius);
    let span = distance(from, to) / 3.;
    let a = lerp(from, previous, -span / distance(from, previous).max(1e-9));
    let b = lerp(to, next, -span / distance(to, next).max(1e-9));
    std::array::from_fn(|i| {
        let t = i as f64 / 16.;
        let ab = lerp(a, b, t);
        let p = lerp(lerp(from, a, t), ab, t);
        let q = lerp(ab, lerp(b, to, t), t);
        let [u, angle, _] = lerp(p, q, t);
        [u, angle, from[2] + (to[2] - from[2]) * t]
    })
}

fn helix(
    surface: &Surface,
    axial: [f64; 2],
    entry: Pose,
    top: f64,
    params: AdaptiveParams,
) -> Option<Vec<Pose>> {
    let [u, angle, z] = entry;
    let scale = z.hypot(surface.offset);
    let radius = (surface.cutter_diameter * 0.25).max(0.1);
    let turns = count(top - z, params.fine_stepdown.min(params.stepdown)).ok()?;
    if top <= z || scale < MIN_RADIUS || turns > 64 {
        return None;
    }
    let direction = if params.climb { 1. } else { -1. };
    let steps = turns * 24;
    for side in [-1., 1.] {
        let mut path: Vec<_> = (0..steps)
            .map(|i| {
                let t = i as f64 / steps as f64;
                let (s, c) = (direction * t * turns as f64 * TAU).sin_cos();
                [
                    u + side * radius * (1. - c),
                    angle + radius * s / scale,
                    top + (z - top) * t,
                ]
            })
            .collect();
        path.push(entry);
        if surface.certifies(&path, axial) {
            return Some(path);
        }
    }
    None
}
