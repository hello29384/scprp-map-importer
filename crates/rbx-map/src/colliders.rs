//! Union shape colliders: boxes filling a union's own shape (see
//! `crate::shape`), for the unions the row's box would wall off.

use crate::csg::CsgMesh;
use crate::shape::{self, Pixels, Shape};
use serde_json::Value as J;

/// Most boxes standing in for one union's collision.
const MOST_BOXES: usize = 96;

/// How far past its cells a box may reach where its edges don't fall on the
/// grid's.
const MARGIN: f64 = 0.05;

/// Invisible boxes standing in for `row`'s union shape `mesh` (made at
/// `initial_size`, the shape being `plan` and its cells `pixels`). `None`
/// when the row's own box is the shape (then it collides as exactly that
/// box), or the shape takes more boxes than a map should carry.
pub(crate) fn colliders(row: &J, initial_size: [f64; 3], mesh: &CsgMesh, plan: &Shape, pixels: &Pixels) -> Option<Vec<J>> {
    let _ = initial_size;
    if crate::csg::collides_as_box(size_of(row)?, mesh) {
        return None;
    }
    shape::collider_boxes(plan, pixels, group_of(row), MARGIN, MOST_BOXES)
}

/// A union's shape (`mesh`, made at `initial_size`) and the cells it fills.
pub(crate) fn shape_of(row: &J, initial_size: [f64; 3], mesh: &CsgMesh) -> Option<(Shape, Pixels)> {
    let plan = Shape::mesh_plan(row, initial_size, mesh)?;
    Some((plan.clone(), Pixels::whole(&plan)))
}

/// A row's size as placed.
pub(crate) fn size_of(row: &J) -> Option<[f64; 3]> {
    let size: Vec<f64> = row.get(3)?.as_array()?.iter().map(J::as_f64).collect::<Option<Vec<_>>>()?;
    size.try_into().ok()
}

/// A row's group, for the parts standing in for it.
pub(crate) fn group_of(row: &J) -> usize {
    row.get(15).and_then(J::as_u64).unwrap_or(0) as usize
}
