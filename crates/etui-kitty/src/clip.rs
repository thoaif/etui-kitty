//! Clips egui mesh triangles to a rectangle.

use egui::epaint::Vertex;
use egui::{Color32, Mesh, Pos2, Rect};

/// Clips `mesh` to `rect` in pixels. The input and output meshes are in points.
pub(crate) fn clip_mesh(mesh: &Mesh, rect: Rect, ppp: f32) -> Mesh {
    let mut out = Mesh::with_texture(mesh.texture_id);
    let mut polygon = Vec::with_capacity(7);
    let mut next = Vec::with_capacity(7);
    for triangle in mesh.triangles() {
        let vertices = triangle.map(|i| mesh.vertices[i as usize]);
        let positions = vertices.map(|v| v.pos * ppp);
        if positions.iter().all(|&p| rect.contains(p)) {
            let first = out.vertices.len() as u32;
            out.vertices.extend(vertices);
            out.add_triangle(first, first + 1, first + 2);
            continue;
        }
        if !positions.iter().all(|p| p.is_finite()) {
            continue;
        }
        if !rect.intersects(Rect::from_points(&positions)) {
            continue;
        }
        polygon.clear();
        polygon.extend(
            positions
                .into_iter()
                .zip(vertices)
                .map(|(pos, v)| ClipVertex {
                    pos,
                    uv: v.uv,
                    rgba: v.color.to_array().map(f32::from),
                }),
        );
        for (axis, edge, min) in [
            (0, rect.min.x, true),
            (0, rect.max.x, false),
            (1, rect.min.y, true),
            (1, rect.max.y, false),
        ] {
            let Some(mut prev) = polygon.last().copied() else {
                break;
            };
            let inside = |v: ClipVertex| {
                if min {
                    v.pos[axis] >= edge
                } else {
                    v.pos[axis] <= edge
                }
            };
            next.clear();
            for &curr in &polygon {
                if inside(prev) != inside(curr) && prev.pos[axis] != edge && curr.pos[axis] != edge
                {
                    next.push(intersect(prev, curr, axis, edge));
                }
                if inside(curr) {
                    next.push(curr);
                }
                prev = curr;
            }
            std::mem::swap(&mut polygon, &mut next);
        }
        if polygon.len() >= 3 {
            let first = out.vertices.len() as u32;
            for v in &polygon {
                let [r, g, b, a] = v.rgba.map(|c| c.round() as u8);
                out.vertices.push(Vertex {
                    pos: v.pos / ppp,
                    uv: v.uv,
                    color: Color32::from_rgba_premultiplied(r, g, b, a),
                });
            }
            for i in 1..polygon.len() as u32 - 1 {
                out.add_triangle(first, first + i, first + i + 1);
            }
        }
    }
    out
}

#[derive(Clone, Copy)]
struct ClipVertex {
    pos: Pos2,
    uv: Pos2,
    rgba: [f32; 4],
}

fn intersect(mut a: ClipVertex, mut b: ClipVertex, axis: usize, edge: f32) -> ClipVertex {
    // Shared triangle edges must give the same intersection in either direction.
    if a.pos[axis] > b.pos[axis] {
        std::mem::swap(&mut a, &mut b);
    }
    let lo = f64::from(a.pos[axis]);
    let t = (f64::from(edge) - lo) / (f64::from(b.pos[axis]) - lo);
    let lerp = |a: f32, b: f32| (f64::from(a) + (f64::from(b) - f64::from(a)) * t) as f32;
    let mut pos = Pos2::new(lerp(a.pos.x, b.pos.x), lerp(a.pos.y, b.pos.y));
    pos[axis] = edge;
    ClipVertex {
        pos,
        uv: Pos2::new(lerp(a.uv.x, b.uv.x), lerp(a.uv.y, b.uv.y)),
        rgba: std::array::from_fn(|i| lerp(a.rgba[i], b.rgba[i])),
    }
}
