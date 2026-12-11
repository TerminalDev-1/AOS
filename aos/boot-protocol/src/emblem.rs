//! The AOS emblem (an A with an electric-blue lightning bolt), drawn from
//! polygons so the loader's boot screen and the kernel's full-screen
//! moments use the same artwork at any size. The artwork is 40 x 40 units.

/// Side of the artwork, in units.
pub const UNITS: usize = 40;

pub const A: &[(i32, i32)] = &[(16, 3), (24, 3), (38, 37), (29, 37), (25, 27), (15, 27), (11, 37), (2, 37)];
pub const COUNTER: &[(i32, i32)] = &[(20, 12), (16, 22), (24, 22)];
pub const BOLT: &[(i32, i32)] = &[(29, 13), (15, 25), (22, 25), (15, 36), (32, 21), (24, 21)];
const SPARK: &[(i32, i32)] = &[(8, 2), (3, 10), (7, 10), (4, 17), (13, 7), (8, 7)];

/// Whether the point (in quarter units) is inside the polygon moved by
/// (`move_x`, `move_y`) quarter units.
fn inside(px: i32, py: i32, shape: &[(i32, i32)], move_x: i32, move_y: i32) -> bool {
    let mut odd = false;
    for edge in 0..shape.len() {
        let (ax, ay) = shape[edge];
        let (bx, by) = shape[(edge + 1) % shape.len()];
        let (ax, ay) = (ax * 4 + move_x, ay * 4 + move_y);
        let (bx, by) = (bx * 4 + move_x, by * 4 + move_y);
        if (ay > py) != (by > py) {
            let left = (px - ax) * (by - ay);
            let right = (bx - ax) * (py - ay);
            if (by > ay && left < right) || (by < ay && left > right) {
                odd = !odd;
            }
        }
    }
    odd
}

/// Coverage 0..=255 of a shape at one pixel, 4 x 4 samples per pixel.
fn coverage(col: usize, row: usize, scale: usize, shape: &[(i32, i32)], move_x: i32, move_y: i32) -> u8 {
    let mut hit = 0u32;
    for sy in 0..4 {
        for sx in 0..4 {
            let px = ((col * 16 + sx * 4 + 2) / (4 * scale)) as i32;
            let py = ((row * 16 + sy * 4 + 2) / (4 * scale)) as i32;
            if inside(px, py, shape, move_x, move_y) { hit += 1; }
        }
    }
    (hit * 255 / 16) as u8
}

/// The four layers at one pixel of the emblem drawn at `scale` pixels per
/// unit: the A (with its counter cut out), a halo around the bolt, the bolt
/// and the sparks.
pub fn ink(col: usize, row: usize, scale: usize) -> [u8; 4] {
    let scale = scale.max(1);
    let body = coverage(col, row, scale, A, 0, 0)
        .saturating_sub(coverage(col, row, scale, COUNTER, 0, 0));
    let step = (4 / scale as i32).max(1);
    let halo = [(-step, 0), (step, 0), (0, -step), (0, step)].into_iter()
        .map(|(dx, dy)| coverage(col, row, scale, BOLT, dx, dy)).max().unwrap_or(0) / 3;
    [body, halo, coverage(col, row, scale, BOLT, 0, 0), coverage(col, row, scale, SPARK, 0, 0)]
}
