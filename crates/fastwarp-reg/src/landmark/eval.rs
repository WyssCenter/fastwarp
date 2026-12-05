// SPDX-FileCopyrightText: 2026 Wyss Center for Bio and Neuroengineering
// SPDX-License-Identifier: Apache-2.0

//! Evaluation of a [`LandmarkField`] on grids and point sets.
//!
//! On a grid each landmark visits only the voxels of its support (the box of its cutoff sphere in
//! index space); landmarks are bucketed per slice and the slices run in parallel. Within a voxel the
//! terms are added in landmark order, as in [`LandmarkField::evaluate`]. With an orthonormal grid
//! direction the kernel separates into three 1-D factors per landmark, so a voxel costs two
//! multiplications instead of an exponential; the result differs from the point evaluation only by
//! rounding. Other directions use the point formula voxel by voxel.

use std::collections::HashMap;

use rayon::prelude::*;

use super::{dist2, psi, LandmarkField, CUTOFF_RADII};
use crate::error::{invalid, Result};
use crate::field_ops::VectorField;
use crate::grid::Grid;
use crate::linalg::{mat3_inverse, Mat3, Vec3};

const ORTHONORMAL_TOLERANCE: f64 = 1e-9;
const MIN_LANDMARKS_FOR_BINS: usize = 16;

/// The interaction grid of a field spacing: origin and direction of `field_grid`, isotropic
/// `spacing`, and `int(n · h / spacing)` voxels per axis (`n` voxels of spacing `h` in
/// `field_grid`, truncated), as WarpDrive sizes its grid. Fails for a non-positive spacing or when
/// an axis gets no voxel.
pub fn interaction_grid(field_grid: &Grid, spacing: f64) -> Result<Grid> {
    if !spacing.is_finite() || spacing <= 0.0 {
        return Err(invalid(
            "interaction grid",
            format!("spacing must be positive and finite, got {spacing}"),
        ));
    }
    let n = field_grid.size();
    let h = field_grid.spacing();
    let mut size = [0usize; 3];
    for a in 0..3 {
        let extent = (n[a] as f64 * h[a] / spacing).trunc();
        if extent < 1.0 {
            return Err(invalid(
                "interaction grid",
                format!("spacing {spacing} mm leaves axis {a} without a voxel"),
            ));
        }
        size[a] = extent as usize;
    }
    Grid::new(
        size,
        [spacing; 3],
        field_grid.origin(),
        field_grid.direction(),
    )
}

fn is_orthonormal(d: &Mat3) -> bool {
    for a in 0..3 {
        for b in 0..3 {
            let dot: f64 = (0..3).map(|r| d[r][a] * d[r][b]).sum();
            let want = if a == b { 1.0 } else { 0.0 };
            if (dot - want).abs() > ORTHONORMAL_TOLERANCE {
                return false;
            }
        }
    }
    true
}

fn axis_range(centre: f64, half: f64, n: usize) -> Option<(usize, usize)> {
    let lo = (centre - half).ceil().max(0.0);
    let hi = (centre + half).floor().min(n as f64 - 1.0);
    if !(lo.is_finite() && hi.is_finite()) || lo > hi {
        return None;
    }
    Some((lo as usize, hi as usize))
}

struct Support {
    lo: [usize; 3],
    hi: [usize; 3],
    reach2: f64,
    sep: Option<[Vec<(f64, f64)>; 3]>,
}

fn support(
    field: &LandmarkField,
    l: usize,
    grid: &Grid,
    half_per_mm: &Vec3,
    ortho: bool,
) -> Option<Support> {
    let rho = field.radii[l];
    let reach = CUTOFF_RADII * rho;
    let centre = grid.point_to_index(field.centres[l]);
    let size = grid.size();
    let mut lo = [0usize; 3];
    let mut hi = [0usize; 3];
    for a in 0..3 {
        let half = reach * half_per_mm[a] * (1.0 + 1e-12) + 1e-9;
        let (l0, h0) = axis_range(centre[a], half, size[a])?;
        lo[a] = l0;
        hi[a] = h0;
    }
    let sep = ortho.then(|| {
        let spacing = grid.spacing();
        std::array::from_fn(|a| {
            (lo[a]..=hi[a])
                .map(|i| {
                    let d = spacing[a] * (i as f64 - centre[a]);
                    let d2 = d * d;
                    (d2, psi(d2, rho))
                })
                .collect()
        })
    });
    Some(Support {
        lo,
        hi,
        reach2: reach * reach,
        sep,
    })
}

pub(super) fn evaluate_grid(field: &LandmarkField, grid: &Grid) -> Result<VectorField> {
    let size = grid.size();
    let (nx, ny) = (size[0], size[1]);
    let mut data = vec![[0.0f64; 3]; grid.num_voxels()];
    if field.is_empty() {
        return VectorField::from_vec(*grid, data);
    }
    let direction = grid.direction();
    let ortho = is_orthonormal(&direction);
    let spacing = grid.spacing();
    let mut scaled = direction;
    for row in &mut scaled {
        for (c, cell) in row.iter_mut().enumerate() {
            *cell *= spacing[c];
        }
    }
    let index_from_offset = mat3_inverse(&scaled)
        .ok_or_else(|| invalid("landmark field", "singular grid direction"))?;
    let half_per_mm: Vec3 = std::array::from_fn(|a| {
        let r = index_from_offset[a];
        (r[0] * r[0] + r[1] * r[1] + r[2] * r[2]).sqrt()
    });
    let supports: Vec<Option<Support>> = (0..field.len())
        .into_par_iter()
        .map(|l| support(field, l, grid, &half_per_mm, ortho))
        .collect();
    let mut buckets: Vec<Vec<usize>> = vec![Vec::new(); size[2]];
    for (l, s) in supports.iter().enumerate() {
        if let Some(s) = s {
            for bucket in &mut buckets[s.lo[2]..=s.hi[2]] {
                bucket.push(l);
            }
        }
    }
    data.par_chunks_mut(nx * ny)
        .enumerate()
        .for_each(|(k, slab)| {
            for &l in &buckets[k] {
                let Some(s) = &supports[l] else { continue };
                let c = field.coefficients[l];
                match &s.sep {
                    Some([fx, fy, fz]) => {
                        let (dz2, wz) = fz[k - s.lo[2]];
                        for j in s.lo[1]..=s.hi[1] {
                            let (dy2, wy) = fy[j - s.lo[1]];
                            let dyz2 = dy2 + dz2;
                            if dyz2 > s.reach2 {
                                continue;
                            }
                            let wyz = wy * wz;
                            let row = &mut slab[j * nx + s.lo[0]..=j * nx + s.hi[0]];
                            for (cell, &(dx2, wx)) in row.iter_mut().zip(fx) {
                                if dx2 + dyz2 <= s.reach2 {
                                    let w = wx * wyz;
                                    for a in 0..3 {
                                        cell[a] += c[a] * w;
                                    }
                                }
                            }
                        }
                    }
                    None => {
                        let t = field.centres[l];
                        let rho = field.radii[l];
                        for j in s.lo[1]..=s.hi[1] {
                            for i in s.lo[0]..=s.hi[0] {
                                let x = grid.index_to_point([i as f64, j as f64, k as f64]);
                                let d2 = dist2(x, t);
                                if d2 <= s.reach2 {
                                    let w = psi(d2, rho);
                                    let cell = &mut slab[j * nx + i];
                                    for a in 0..3 {
                                        cell[a] += c[a] * w;
                                    }
                                }
                            }
                        }
                    }
                }
            }
        });
    VectorField::from_vec(*grid, data)
}

struct Bins {
    cell: f64,
    map: HashMap<[i64; 3], Vec<usize>>,
}

impl Bins {
    fn new(field: &LandmarkField) -> Option<Self> {
        let max_radius = field.radii.iter().cloned().fold(0.0f64, f64::max);
        let cell = CUTOFF_RADII * max_radius;
        if !(cell.is_finite() && cell > 0.0) {
            return None;
        }
        let mut map: HashMap<[i64; 3], Vec<usize>> = HashMap::new();
        for (l, t) in field.centres.iter().enumerate() {
            map.entry(Self::key(cell, *t)).or_default().push(l);
        }
        Some(Self { cell, map })
    }

    fn key(cell: f64, p: Vec3) -> [i64; 3] {
        std::array::from_fn(|a| (p[a] / cell).floor() as i64)
    }

    fn mark_candidates(&self, x: Vec3, bits: &mut [u64]) {
        bits.fill(0);
        let k = Self::key(self.cell, x);
        for dz in -1i64..=1 {
            for dy in -1i64..=1 {
                for dx in -1i64..=1 {
                    let key = [
                        k[0].saturating_add(dx),
                        k[1].saturating_add(dy),
                        k[2].saturating_add(dz),
                    ];
                    if let Some(ids) = self.map.get(&key) {
                        for &l in ids {
                            bits[l >> 6] |= 1u64 << (l & 63);
                        }
                    }
                }
            }
        }
    }
}

pub(super) fn evaluate_points(field: &LandmarkField, points: &[Vec3]) -> Vec<Vec3> {
    let bins = if field.len() >= MIN_LANDMARKS_FOR_BINS {
        Bins::new(field)
    } else {
        None
    };
    let Some(bins) = bins else {
        return points.par_iter().map(|&x| field.evaluate(x)).collect();
    };
    let words = field.len().div_ceil(64);
    points
        .par_iter()
        .map_init(
            || vec![0u64; words],
            |bits, &x| {
                if x.iter().any(|v| !v.is_finite()) {
                    return field.evaluate(x);
                }
                bins.mark_candidates(x, bits);
                let mut acc = [0.0; 3];
                for (w, &word) in bits.iter().enumerate() {
                    let mut b = word;
                    while b != 0 {
                        let l = w * 64 + b.trailing_zeros() as usize;
                        field.add_term(l, x, &mut acc);
                        b &= b - 1;
                    }
                }
                acc
            },
        )
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::linalg::IDENTITY3;

    #[test]
    fn interaction_grid_truncates_like_warpdrive() {
        let dir = [[0.0, -1.0, 0.0], [1.0, 0.0, 0.0], [0.0, 0.0, 1.0]];
        let g = Grid::new(
            [197, 233, 189],
            [1.0, 1.0, 1.0],
            [-98.0, -134.0, -72.0],
            dir,
        )
        .unwrap();
        let ig = interaction_grid(&g, 2.0).unwrap();
        assert_eq!(ig.size(), [98, 116, 94]);
        assert_eq!(ig.spacing(), [2.0; 3]);
        assert_eq!(ig.origin(), g.origin());
        assert_eq!(ig.direction(), dir);
        let g = Grid::new([10, 10, 10], [0.5, 0.5, 0.5], [0.0; 3], IDENTITY3).unwrap();
        assert_eq!(interaction_grid(&g, 3.0).unwrap().size(), [1, 1, 1]);
        assert!(interaction_grid(&g, 6.0).is_err());
        assert!(interaction_grid(&g, 0.0).is_err());
    }

    #[test]
    fn axis_range_clips_and_rejects_outside() {
        assert_eq!(axis_range(5.0, 2.0, 10), Some((3, 7)));
        assert_eq!(axis_range(-1.0, 2.0, 10), Some((0, 1)));
        assert_eq!(axis_range(-5.0, 2.0, 10), None);
        assert_eq!(axis_range(11.0, 2.5, 10), Some((9, 9)));
    }
}
