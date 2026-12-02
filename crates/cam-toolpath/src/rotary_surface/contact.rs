//! Cutter-tip clearance against independently tessellated CAD. The tree is
//! built once in the material frame; each query rotates only visited bounds
//! and candidate triangles.
use crate::parallel::{drop_ball, flat_height};
use crate::CancelToken;
use cam_model::{StockToLeave, Tool, ToolKind};

type Vertex = [f64; 3];
pub(super) type Triangle = [Vertex; 3];

#[derive(Clone, Copy)]
struct Bounds {
    lo: Vertex,
    hi: Vertex,
}

impl Bounds {
    fn of(points: impl Iterator<Item = Vertex>) -> Self {
        let mut lo = [f64::INFINITY; 3];
        let mut hi = [f64::NEG_INFINITY; 3];
        for point in points {
            for axis in 0..3 {
                lo[axis] = lo[axis].min(point[axis]);
                hi[axis] = hi[axis].max(point[axis]);
            }
        }
        Self { lo, hi }
    }

    fn width(self, i: usize) -> f64 {
        self.hi[i] - self.lo[i]
    }

    fn projected(self, c: f64, s: f64) -> (f64, f64, f64) {
        let [v0, v1] = [self.lo[1] * c, self.hi[1] * c];
        let [v2, v3] = [-self.lo[2] * s, -self.hi[2] * s];
        (
            v0.min(v1) + v2.min(v3),
            v0.max(v1) + v2.max(v3),
            (self.lo[1] * s).max(self.hi[1] * s) + (self.lo[2] * c).max(self.hi[2] * c),
        )
    }
}

struct Face {
    triangle: Triangle,
    bounds: Bounds,
}

enum Children {
    Branch(Box<Node>, Box<Node>),
    Leaf(std::ops::Range<usize>),
}

struct Node {
    bounds: Bounds,
    children: Children,
}

impl Node {
    fn build(faces: &mut [Face], start: usize, cancel: &CancelToken) -> Result<Self, String> {
        if cancel.is_cancelled() {
            return Err("Rotary calculation cancelled".into());
        }
        let bounds = Bounds::of(faces.iter().flat_map(|f| [f.bounds.lo, f.bounds.hi]));
        let children = if faces.len() <= 12 {
            Children::Leaf(start..start + faces.len())
        } else {
            let axis = (0..3)
                .max_by(|&a, &b| bounds.width(a).total_cmp(&bounds.width(b)))
                .unwrap();
            let middle = faces.len() / 2;
            faces.select_nth_unstable_by(middle, |a, b| {
                (a.bounds.lo[axis] + a.bounds.hi[axis])
                    .total_cmp(&(b.bounds.lo[axis] + b.bounds.hi[axis]))
            });
            let (left, right) = faces.split_at_mut(middle);
            Children::Branch(
                Box::new(Self::build(left, start, cancel)?),
                Box::new(Self::build(right, start + middle, cancel)?),
            )
        };
        Ok(Self { bounds, children })
    }
}

/// A flat disk at a height above the tip. Stair-stepping the bull nose from
/// below encloses the physical corner and cannot gouge through it.
type Disk = (f64, f64);

pub(super) struct Cutter {
    ball: Option<f64>,
    disks: Vec<Disk>,
    radius: f64,
    radial_stock: f64,
    axial_stock: f64,
}

impl Cutter {
    pub(super) fn reach(&self) -> f64 {
        self.radius
    }

    pub(super) fn new(tool: &Tool, allowance: StockToLeave) -> Result<Self, String> {
        let r = tool.radius();
        let flute = tool.flute_len();
        let (radial_stock, axial_stock) = allowance.effective();
        if [
            r,
            flute,
            tool.length,
            tool.exposed_len(),
            tool.shank_dia(),
            tool.neck_dia(),
        ]
        .into_iter()
        .any(|v| !v.is_finite() || v <= 0.)
            || flute > tool.length
            || [radial_stock, axial_stock]
                .into_iter()
                .any(|v| !v.is_finite() || v < 0.)
        {
            return Err(
                "Rotary machining needs valid tool dimensions and nonnegative stock allowances"
                    .into(),
            );
        }
        let shoulder = tool.shoulder_len();
        let mut disks = Vec::new();
        let mut ball = None;
        match tool.kind {
            ToolKind::EndMill | ToolKind::RoughingMill => disks.push((r, 0.)),
            ToolKind::BallMill if flute >= r => ball = Some(r),
            ToolKind::BullNose { corner_radius: corner }
                if corner > 0. && corner <= r && flute >= corner =>
            {
                const SLICES: usize = 12;
                for i in 0..SLICES {
                    let z = i as f64 * corner / SLICES as f64;
                    let top = (i + 1) as f64 * corner / SLICES as f64;
                    disks.push((r - corner + (top * (2. * corner - top)).sqrt(), z));
                }
            }
            _ => return Err("Rotary machining supports flat, ball and bull-nose end mills with valid cutting lengths".into()),
        }
        if shoulder > flute {
            disks.push((tool.neck_dia() * 0.5, flute));
        }
        if tool.exposed_len() > shoulder {
            disks.push((tool.shank_dia() * 0.5, shoulder));
        }
        let radius = disks.iter().fold(r, |reach, disk| reach.max(disk.0));
        Ok(Self {
            ball,
            disks,
            radius,
            radial_stock,
            axial_stock,
        })
    }
}

pub(super) struct Contact {
    faces: Vec<Face>,
    root: Node,
    pub(super) max_radius: f64,
    mesh_error: f64,
}

impl Contact {
    pub(super) fn new(
        mesh: Vec<Triangle>,
        mesh_error: f64,
        cancel: &CancelToken,
    ) -> Result<Self, String> {
        let mut faces: Vec<_> = mesh
            .into_iter()
            .map(|triangle| Face {
                bounds: Bounds::of(triangle.into_iter()),
                triangle,
            })
            .collect();
        let max_radius = faces
            .iter()
            .flat_map(|face| face.triangle)
            .map(|[_, v, w]| v.hypot(w))
            .fold(0., f64::max);
        let root = Node::build(&mut faces, 0, cancel)?;
        Ok(Self {
            faces,
            root,
            max_radius,
            mesh_error,
        })
    }

    /// Upper bound on required tip Z over an axial/rotary rectangle. A moving
    /// model point stays within the inflated planar footprint. Its vertical
    /// error is bounded separately, including the independent mesh error.
    /// The square/corner-tool disks are conservative. For a ball, growing the
    /// sphere while keeping its centre height encloses the shifted sphere.
    pub(super) fn height(
        &self,
        cutter: &Cutter,
        point: [f64; 2],
        offset: f64,
        half_axial: f64,
        half_angle: f64,
    ) -> Option<f64> {
        let half_angle = half_angle.abs();
        let rotation = 2. * self.max_radius * (half_angle * 0.5).sin();
        let error = self.mesh_error;
        let grow = (half_axial + cutter.axial_stock).hypot(rotation) + error + cutter.radial_stock;
        let reach = cutter.radius + grow;
        let rise =
            (offset.abs() + reach) * half_angle.sin() + self.max_radius * (1. - half_angle.cos());
        let (s, c) = point[1].sin_cos();
        let query = Query {
            cutter,
            p: [point[0], offset, 0.],
            c,
            s,
            grow,
            reach,
        };
        let mut best = f64::NEG_INFINITY;
        query.visit(self, &self.root, &mut best);
        best.is_finite()
            .then_some(best + rise + error + cutter.radial_stock)
    }
}

struct Query<'a> {
    cutter: &'a Cutter,
    p: Vertex,
    c: f64,
    s: f64,
    grow: f64,
    reach: f64,
}

impl Query<'_> {
    fn upper(&self, bounds: Bounds) -> f64 {
        if bounds.hi[0] < self.p[0] - self.reach || bounds.lo[0] > self.p[0] + self.reach {
            return f64::NEG_INFINITY;
        }
        let (lo, hi, top) = bounds.projected(self.c, self.s);
        if hi < self.p[1] - self.reach || lo > self.p[1] + self.reach {
            return f64::NEG_INFINITY;
        }
        // An inflated ball can extend below its nominal tip by grow.
        top + self.grow
    }

    fn visit(&self, contact: &Contact, node: &Node, best: &mut f64) {
        if self.upper(node.bounds) <= *best {
            return;
        }
        match &node.children {
            Children::Branch(left, right) => {
                let (first, second) = if self.upper(left.bounds) >= self.upper(right.bounds) {
                    (left, right)
                } else {
                    (right, left)
                };
                self.visit(contact, first, best);
                self.visit(contact, second, best);
            }
            Children::Leaf(range) => {
                for face in &contact.faces[range.clone()] {
                    if self.upper(face.bounds) <= *best {
                        continue;
                    }
                    let triangle = face
                        .triangle
                        .map(|[u, v, w]| [u, v * self.c - w * self.s, v * self.s + w * self.c]);
                    if let Some(radius) = self.cutter.ball {
                        if let Some(z) = drop_ball(self.p, &triangle, radius + self.grow) {
                            *best = best.max(z + self.grow);
                        }
                    }
                    for &(radius, height) in &self.cutter.disks {
                        if let Some(z) = flat_height(self.p, &triangle, radius + self.grow) {
                            *best = best.max(z - height);
                        }
                    }
                }
            }
        }
    }
}
