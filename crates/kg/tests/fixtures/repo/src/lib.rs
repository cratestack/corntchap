//! Shapes.
pub mod shape;

use shape::{Shape, Square};
use fmt_lib::fmt_num;

/// Total area of unit squares.
pub fn total(n: u32) -> f64 {
    let sq = Square::new(1.0);
    sq.area() * n as f64
}

pub fn report() -> String {
    fmt_num(total(3))
}
