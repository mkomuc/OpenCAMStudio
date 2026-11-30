use std::f64::consts::{PI, TAU};

use cam_cldata::{ArcDir, MoveKind, Point3, Program, Step, Tag};
use cam_geo::Point;
use cam_model::{Plunge, MAX_PROFILE_MOVES};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Exit {
    EntryPoint,
    FloorSeam,
}

/// Descend at the specified angle, finish the interrupted turn at depth, and
/// return the XY point where the next move should start.
#[allow(clippy::too_many_arguments)]
pub(crate) fn emit(
    program: &mut Program,
    start: Point,
    inward: (f64, f64),
    top: f64,
    bottom: f64,
    plunge: Plunge,
    feed: f64,
    tag: Tag,
    exit: Exit,
) -> Result<Point, String> {
    let Plunge::Helix {
        radius,
        ramp_angle_deg,
        taper_angle_deg,
        ..
    } = plunge
    else {
        unreachable!("expected a helical plunge");
    };
    plunge.validate_helix()?;
    let drop = top - bottom;
    let slope = ramp_angle_deg.to_radians().tan();
    let taper = (taper_angle_deg.to_radians() / 2.0).tan();
    let radial_fraction = drop * taper / radius;
    if radial_fraction >= 1.0 {
        return Err("Ramp taper reaches the helix centre before or at the target depth. Reduce the taper or ramp clearance, use a smaller stepdown, or increase the helix diameter.".into());
    }
    let tapered = radial_fraction > f64::EPSILON;
    let return_to_entry = tapered && exit == Exit::EntryPoint;
    let (sweep, descent_count, log_span) = if tapered {
        // dr/dz is fixed by the cone. Choose a constant radius ratio, then
        // solve each angular step from the XY chord length needed for dz.
        let radial_slope = slope * taper;
        let spiral_rate = radial_slope / (1.0 - radial_slope * radial_slope).sqrt();
        let log_span = -(-radial_fraction).ln_1p();
        // Bound the chord error using the spiral's maximum second derivative in XY.
        let chord_step =
            (8.0 * crate::emit::ARCFIT_TOL / (radius * (1.0 + spiral_rate * spiral_rate))).sqrt();
        let max_step = chord_step.min(5_f64.to_radians());
        let max_log_step = 2.0 * (spiral_rate * (max_step / 2.0).sin()).asinh();
        let count = (log_span / max_log_step).ceil().max(1.0);
        let half_chord = (log_span / count / 2.0).sinh() / spiral_rate;
        (2.0 * half_chord.asin() * count, count, log_span)
    } else {
        let sweep = drop / (radius * slope);
        (sweep, (sweep / PI).ceil().max(1.0), 0.0)
    };
    let turns_fraction = sweep.rem_euclid(TAU);
    let floor_sweep = if turns_fraction.min(TAU - turns_fraction) < 1e-9 && sweep >= PI {
        0.0
    } else {
        TAU - turns_fraction
    };
    let floor_count = (floor_sweep / PI).ceil();
    let needed = descent_count + floor_count + f64::from(return_to_entry);
    if !needed.is_finite() || needed > MAX_PROFILE_MOVES.saturating_sub(program.len()) as f64 {
        return Err("Helix motion budget exceeded. Increase the ramping angle or reduce the ramp clearance or stepdown.".into());
    }
    let centre = Point::new(start.x + inward.0 * radius, start.y + inward.1 * radius);
    let at = |angle: f64, r: f64, z: f64| {
        let (sin, cos) = angle.sin_cos();
        Point3::new(
            centre.x - r * (inward.0 * cos - inward.1 * sin),
            centre.y - r * (inward.1 * cos + inward.0 * sin),
            z,
        )
    };
    let arc = |end: Point3, tag| Step::Arc {
        end,
        center: Point3::new(centre.x, centre.y, end.z),
        dir: ArcDir::Ccw,
        feed,
        tag,
    };
    let bottom_radius = radius * (1.0 - radial_fraction);
    let descent_count = descent_count as usize;
    for i in 1..=descent_count {
        let fraction = i as f64 / descent_count as f64;
        let final_move = i == descent_count;
        let angle = if final_move && floor_count == 0.0 {
            0.0
        } else {
            sweep * fraction
        };
        if tapered {
            let radius_change = -(-log_span * fraction).exp_m1();
            let (r, z) = if final_move {
                (bottom_radius, bottom)
            } else {
                (
                    radius * (1.0 - radius_change),
                    top - drop * (radius_change / radial_fraction),
                )
            };
            program.push(Step::Linear {
                to: at(angle, r, z),
                feed,
                tag,
            });
        } else {
            let z = if final_move {
                bottom
            } else {
                top - drop * fraction
            };
            let end = if final_move && floor_count == 0.0 {
                Point3::new(start.x, start.y, z)
            } else {
                at(angle, radius, z)
            };
            program.push(arc(end, tag));
        }
    }
    let floor_tag = Tag {
        kind: MoveKind::Cutting,
        ..tag
    };
    let floor_count = floor_count as usize;
    let floor_radius = if tapered { bottom_radius } else { radius };
    let floor_end = if tapered {
        at(0.0, bottom_radius, bottom)
    } else {
        Point3::new(start.x, start.y, bottom)
    };
    for i in 1..=floor_count {
        let end = if i < floor_count {
            at(
                turns_fraction + floor_sweep * i as f64 / floor_count as f64,
                floor_radius,
                bottom,
            )
        } else {
            floor_end
        };
        program.push(arc(end, floor_tag));
    }
    if return_to_entry {
        program.push(Step::Linear {
            to: Point3::new(start.x, start.y, bottom),
            feed,
            tag: floor_tag,
        });
        return Ok(start);
    }
    Ok(Point::new(floor_end.x, floor_end.y))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tapered_helix_uses_the_included_angle_and_holds_the_ramp_angle_on_each_chord() {
        let start = Point::new(3.0, 0.0);
        let link = Tag::new(1, MoveKind::Link);
        let plunge = Tag::new(1, MoveKind::Plunge);
        let mut program = Program::new();
        let mut previous = Point3::new(3.0, 0.0, 2.0);
        program.push(Step::Rapid {
            to: previous,
            tag: link,
        });
        emit(
            &mut program,
            start,
            (-1.0, 0.0),
            2.0,
            -6.0,
            Plunge::Helix {
                radius: 3.0,
                ramp_angle_deg: 2.0,
                taper_angle_deg: 12.0,
                ramp_clearance: None,
            },
            100.0,
            plunge,
            Exit::EntryPoint,
        )
        .unwrap();
        program.validate().unwrap();
        for step in &program.steps()[1..] {
            let Step::Linear { to, tag, .. } = *step else {
                break;
            };
            if tag != plunge {
                break;
            }
            let xy = (to.x - previous.x).hypot(to.y - previous.y);
            let actual_angle = ((previous.z - to.z) / xy).atan().to_degrees();
            assert!((actual_angle - 2.0).abs() < 1e-9);
            let radius = 3.0 - (2.0 - to.z) * 6_f64.to_radians().tan();
            assert!((to.x.hypot(to.y) - radius).abs() < 1e-9);
            previous = to;
        }
        assert_eq!(previous.z, -6.0);
        assert!(matches!(
            program.steps().last(),
            Some(Step::Linear { to, .. }) if *to == Point3::new(start.x, start.y, -6.0)
        ));
    }
}
