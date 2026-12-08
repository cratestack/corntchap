pub trait Shape {
    fn area(&self) -> f64;
}

pub struct Square {
    side: f64,
}

impl Square {
    pub fn new(side: f64) -> Self {
        Square { side }
    }

    pub fn perimeter(&self) -> f64 {
        self.side * 4.0
    }
}

impl Shape for Square {
    fn area(&self) -> f64 {
        self.side * self.side
    }
}

fn helper() -> u32 {
    1
}

fn helper_two() -> u32 {
    2
}
