pub const MIN_CELL_PX: f32 = 1.0;
const MAX_CELL_PX: f32 = 20.0;

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum ZoomAxis {
    Horizontal,
    Vertical,
    Both,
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

    pub fn set_default_width(&mut self) {
        self.width_px = Self::default().width_px;
    }

    pub fn zoom(&mut self, axis: ZoomAxis, factor: f32) {
        let factor = if axis == ZoomAxis::Both {
            factor.clamp(
                MIN_CELL_PX / self.width_px.min(self.height_px),
                MAX_CELL_PX / self.width_px.max(self.height_px),
            )
        } else {
            factor
        };
        if axis != ZoomAxis::Vertical {
            self.width_px = (self.width_px * factor).clamp(MIN_CELL_PX, MAX_CELL_PX);
        }
        if axis != ZoomAxis::Horizontal {
            self.height_px = (self.height_px * factor).clamp(MIN_CELL_PX, MAX_CELL_PX);
        }
    }
}
