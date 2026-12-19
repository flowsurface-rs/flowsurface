use crate::window::PixelRatio;
use iced::Rectangle;

#[repr(C)]
#[derive(Copy, Clone, Debug, bytemuck::Pod, bytemuck::Zeroable)]
pub struct CameraUniform {
    pub center_px: [f32; 2],
    pub viewport_px: [f32; 2],
    pub pixel_ratio: f32,
    pub origin_x: f32,
}

#[repr(C)]
#[derive(Copy, Clone, Debug, bytemuck::Pod, bytemuck::Zeroable)]
pub struct Camera {
    pub offset_px: [f32; 2], // chart coord of "live" point (x=0 at latest bucket end)
    pub right_pad_frac: f32, // fraction of viewport width reserved for x>0
}

impl Default for Camera {
    fn default() -> Self {
        Self {
            offset_px: [0.0, 0.0],
            right_pad_frac: 0.10, // right padding used for current orderbook
        }
    }
}

impl Camera {
    pub fn reset_to_live_edge(&mut self, viewport_w: f32, reset_y: bool) {
        self.reset_offset_x(viewport_w);

        if reset_y {
            self.offset_px[1] = 0.0;
        }
    }

    /// Reset offset_px.x to starting state.
    /// Note: right padding is applied in `center()` via `right_edge()`,
    /// so offset_px.x should represent the live boundary at chart x = 0
    pub fn reset_offset_x(&mut self, _viewport_w: f32) {
        self.offset_px[0] = 0.0;
    }

    /// Price at the camera's Y-center (chart y = camera.offset_px[1])
    pub fn price_at_center(
        &self,
        row_height: f32,
        base_price: exchange::unit::Price,
        step: exchange::unit::PriceStep,
    ) -> Option<exchange::unit::Price> {
        let y = self.offset_px[1];

        if !row_height.is_finite() || row_height <= 0.0 || !y.is_finite() {
            return Some(base_price);
        }

        let steps_f = (-(y) / row_height).round();
        let steps_i = steps_f as i64;

        base_price.checked_add_steps(steps_i, step)
    }

    fn right_pad_px(&self, viewport_w: f32) -> f32 {
        viewport_w * self.right_pad_frac
    }

    #[inline]
    pub fn right_edge(&self, viewport_w: f32) -> f32 {
        self.offset_px[0] + self.right_pad_px(viewport_w)
    }

    #[inline]
    pub fn x_px_bounds(&self, viewport_w: f32) -> (f32, f32) {
        let right = self.right_edge(viewport_w);
        let left = right - viewport_w;
        (left, right)
    }

    #[inline]
    fn center(&self, viewport_w: f32) -> [f32; 2] {
        let right_edge = self.right_edge(viewport_w);
        let center_x = right_edge - (viewport_w * 0.5);
        let center_y = self.offset_px[1];
        [center_x, center_y]
    }

    /// Convert chart coords to screen pixel coords (origin top-left of viewport).
    pub fn chart_to_screen(
        &self,
        chart_x: f32,
        chart_y: f32,
        viewport_w: f32,
        viewport_h: f32,
    ) -> [f32; 2] {
        [
            self.chart_to_screen_x(chart_x, viewport_w),
            self.chart_to_screen_y(chart_y, viewport_w, viewport_h),
        ]
    }

    #[inline]
    pub fn chart_to_screen_x(&self, chart_x: f32, viewport_w: f32) -> f32 {
        let [cx, _] = self.center(viewport_w);
        (chart_x - cx) + viewport_w * 0.5
    }

    #[inline]
    pub fn chart_to_screen_y(&self, chart_y: f32, viewport_w: f32, viewport_h: f32) -> f32 {
        let [_, cy] = self.center(viewport_w);
        (chart_y - cy) + viewport_h * 0.5
    }

    /// Convert a screen pixel (origin top-left of the shader bounds) to chart coords.
    pub fn screen_to_chart(
        &self,
        screen_x: f32,
        screen_y: f32,
        viewport_w: f32,
        viewport_h: f32,
    ) -> [f32; 2] {
        [
            self.screen_to_chart_x(screen_x, viewport_w),
            self.screen_to_chart_y(screen_y, viewport_w, viewport_h),
        ]
    }

    #[inline]
    pub fn screen_to_chart_x(&self, screen_x: f32, viewport_w: f32) -> f32 {
        let [cx, _] = self.center(viewport_w);
        cx + (screen_x - viewport_w * 0.5)
    }

    #[inline]
    pub fn screen_to_chart_y(&self, screen_y: f32, viewport_w: f32, viewport_h: f32) -> f32 {
        let [_, cy] = self.center(viewport_w);
        cy + (screen_y - viewport_h * 0.5)
    }

    pub fn to_uniform(self, bounds: Rectangle, pixel_ratio: PixelRatio) -> CameraUniform {
        CameraUniform {
            center_px: self.center(bounds.width),
            viewport_px: [bounds.width, bounds.height],
            pixel_ratio: pixel_ratio.value(),
            origin_x: bounds.x,
        }
    }
}
