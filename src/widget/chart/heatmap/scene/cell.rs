pub const MIN_CELL_PX: f32 = 1.0;
const MAX_CELL_PX: f32 = 20.0;

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum ZoomAxis {
    Horizontal,
    Vertical,
}

#[derive(Clone, Copy, Debug)]
pub struct Cell {
    width_px: f32,
    height_px: f32,
}

impl Default for Cell {
    fn default() -> Self {
        Self {
            width_px: 2.0,
            height_px: 4.0,
        }
    }
}

impl Cell {
    pub fn width_px(self) -> f32 {
        self.width_px
    }

    pub fn height_px(self) -> f32 {
        self.height_px
    }

    pub fn reset(&mut self, axis: ZoomAxis) {
        let default = Self::default();
        match axis {
            ZoomAxis::Horizontal => self.width_px = default.width_px,
            ZoomAxis::Vertical => self.height_px = default.height_px,
        }
    }

    pub(super) fn resize(&mut self, axis: ZoomAxis, target: f32) -> f32 {
        let dimension = match axis {
            ZoomAxis::Horizontal => &mut self.width_px,
            ZoomAxis::Vertical => &mut self.height_px,
        };
        let old = *dimension;
        *dimension = target.clamp(MIN_CELL_PX, MAX_CELL_PX);
        *dimension / old
    }
}
