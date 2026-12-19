pub mod camera;
pub mod cell;
pub mod depth_grid;
pub mod indicator;
pub mod pipeline;
mod uniform;

use super::Message;
use super::instance::OverlayBuild;
use crate::window::PixelRatio;
use cell::Cell;
pub use cell::ZoomAxis;
use exchange::unit::{Price, PriceStep};
use pipeline::Pipeline;
use uniform::ParamsUniform;

use iced::Rectangle;
use iced::mouse;
use iced::wgpu;
use iced::widget::shader::{self, Viewport};

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

const PX_PER_NOTCH: f32 = 120.0;
const ZOOM_BASE_PER_NOTCH: f32 = 1.08;
const MAX_ABS_NOTCHES_PER_EVENT: f32 = 6.0;

#[derive(Clone, Debug)]
pub struct HeatmapColumnCpu {
    pub x: u32,              // ring x index to update
    pub bid_col: Arc<[u32]>, // len == height
    pub ask_col: Arc<[u32]>, // len == height
}

#[derive(Clone, Debug)]
pub enum HeatmapUpload {
    Full {
        width: u32,
        height: u32,
        bid: Arc<[u32]>, // len == width*height
        ask: Arc<[u32]>, // len == width*height
    },
    Cols {
        width: u32,
        height: u32,
        cols: Arc<[HeatmapColumnCpu]>,
    },
}

impl Default for Scene {
    fn default() -> Self {
        Self::new()
    }
}

pub struct Scene {
    id: u64,

    overlays: Option<Arc<OverlayBuild>>,
    overlay_gen: u64,

    pub camera: camera::Camera,
    pub params: ParamsUniform,

    heatmap_tex_gen: u64,
    heatmap_upload: Option<(u64, HeatmapUpload)>,
    uploaded_generation: Arc<AtomicU64>,

    pub cell: cell::Cell,
}

impl Scene {
    pub fn new() -> Self {
        Self {
            id: next_scene_id(),
            overlays: None,
            overlay_gen: 0,
            camera: camera::Camera::default(),
            params: ParamsUniform::default(),
            heatmap_tex_gen: 1,
            heatmap_upload: None,
            uploaded_generation: Arc::new(AtomicU64::new(1)),
            cell: Cell::default(),
        }
    }

    pub(crate) fn upload_pending(&self) -> bool {
        let uploaded = self.uploaded_generation.load(Ordering::Acquire);
        uploaded != 0 && self.heatmap_upload.is_some() && uploaded < self.heatmap_tex_gen
    }

    pub(crate) fn has_depth_upload(&self) -> bool {
        self.heatmap_upload.is_some()
    }

    pub fn clear(&mut self) {
        self.hide();
        self.heatmap_upload = None;
    }

    pub fn hide(&mut self) {
        self.overlays = None;
    }

    pub(crate) fn set_overlays(&mut self, built: OverlayBuild) {
        self.overlays = Some(Arc::new(built));
        self.overlay_gen = self.overlay_gen.wrapping_add(1);
    }

    /// Is the *profile start boundary* (chart x=0) visible on screen?
    /// Uses the camera's full chart->screen mapping (includes right_pad_frac).
    #[inline]
    pub fn profile_start_visible_x0(&self, viewport_size: iced::Size) -> bool {
        let [vw_px, vh_px] = viewport_size.into();

        if !vw_px.is_finite() || vw_px <= 1.0 || !vh_px.is_finite() || vh_px <= 1.0 {
            return true;
        }

        (0.0..=vw_px).contains(&self.camera.chart_to_screen_x(0.0, vw_px))
    }

    /// Pulls an upload from the grid and schedules it on the scene.
    /// Returns `true` if a full texture upload was scheduled.
    pub fn sync_heatmap_upload_from_grid(
        &mut self,
        grid: &mut depth_grid::GridRing,
        force_full: bool,
    ) -> bool {
        if force_full {
            grid.force_full_upload();
        }

        // A slow or hidden window can receive several snapshots between draws.
        // Keep changes in the ring until prepare() submits the outstanding upload.
        let uploaded = self.uploaded_generation.load(Ordering::Acquire);
        if uploaded == 0 {
            // The renderer lost its texture. Start it from the complete CPU ring.
            grid.force_full_upload();
            self.uploaded_generation
                .store(self.heatmap_tex_gen, Ordering::Release);
        } else if !grid.is_full_dirty() && self.upload_pending() {
            return false;
        }

        let Some(upload) = grid.upload_to_scene() else {
            return false;
        };

        let is_full = matches!(&upload, HeatmapUpload::Full { .. });
        self.heatmap_tex_gen = self.heatmap_tex_gen.wrapping_add(1);
        self.heatmap_upload = Some((self.heatmap_tex_gen, upload));
        is_full
    }

    pub fn sync_palette(&mut self, palette: Option<&depth_grid::HeatmapPalette>) {
        if let Some(p) = palette {
            self.params.set_palette_rgb(p.bid_rgb, p.ask_rgb);
        }
    }

    pub fn zoom_at(
        &mut self,
        axis: ZoomAxis,
        factor: f32,
        anchor: iced::Point,
        size: iced::Size,
    ) -> bool {
        if !factor.is_finite()
            || factor <= 0.
            || !anchor.x.is_finite()
            || !anchor.y.is_finite()
            || !size.width.is_finite()
            || !size.height.is_finite()
            || size.width <= 1.
            || size.height <= 1.
        {
            return false;
        }

        let old = self.cell;
        self.cell.zoom(axis, factor);
        let ratio_x = self.cell.width_px() / old.width_px();
        let ratio_y = self.cell.height_px() / old.height_px();
        if ratio_x == 1.0 && ratio_y == 1.0 {
            return false;
        }

        let [x, y] = self.camera.screen_to_chart(anchor.x, anchor.y, size);
        self.camera.offset_px[0] += x * (ratio_x - 1.0);
        self.camera.offset_px[1] += y * (ratio_y - 1.0);
        true
    }

    pub fn price_view(&self, base: Price, step: PriceStep) -> super::view::PriceView<'_> {
        super::view::PriceView {
            camera: &self.camera,
            base,
            step,
            row_h: self.cell.height_px(),
        }
    }

    pub fn price_at_center(&self, base: Price, step: PriceStep) -> Option<Price> {
        self.price_view(base, step).center_price()
    }
}

impl shader::Program<Message> for Scene {
    type State = Interaction;
    type Primitive = Primitive;

    fn update(
        &self,
        interaction: &mut Interaction,
        event: &iced::Event,
        bounds: Rectangle,
        cursor: iced_core::mouse::Cursor,
    ) -> Option<shader::Action<Message>> {
        match event {
            iced::Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)) => {
                let cursor_in_abs = cursor.position_over(bounds)?;

                *interaction = Interaction {
                    last_bounds: interaction.last_bounds,
                    kind: InteractionKind::Panning {
                        last_position: cursor_in_abs,
                    },
                };
                None
            }
            iced::Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)) => {
                interaction.kind = InteractionKind::None;
                None
            }
            iced::Event::Mouse(mouse::Event::WheelScrolled { delta }) => {
                let cursor_in_relative = cursor.position_in(bounds)?;

                let notches: f32 = match delta {
                    mouse::ScrollDelta::Lines { y, .. } => *y,
                    mouse::ScrollDelta::Pixels { y, .. } => *y / PX_PER_NOTCH,
                }
                .clamp(-MAX_ABS_NOTCHES_PER_EVENT, MAX_ABS_NOTCHES_PER_EVENT);

                let factor = ZOOM_BASE_PER_NOTCH.powf(notches).clamp(0.01, 100.0);

                Some(shader::Action::publish(Message::ZoomAt {
                    factor,
                    cursor: cursor_in_relative,
                }))
            }
            iced::Event::Mouse(mouse::Event::CursorMoved { position }) => {
                if let InteractionKind::Panning { last_position } = &mut interaction.kind
                    && cursor.position_over(bounds).is_some()
                {
                    let delta_px = *position - *last_position;
                    *last_position = *position;

                    Some(shader::Action::publish(Message::PanDeltaPx(delta_px)))
                } else {
                    None
                }
            }
            _ => None,
        }
    }

    fn draw(
        &self,
        _state: &Self::State,
        _cursor: mouse::Cursor,
        _bounds: Rectangle,
    ) -> Self::Primitive {
        let mut params = self.params;
        params.set_cell_px(self.cell.width_px(), self.cell.height_px());
        Primitive {
            id: self.id,
            camera: self.camera,
            params,
            overlays: self.overlays.clone(),
            overlay_gen: self.overlay_gen,
            heatmap_upload: self.heatmap_upload.clone(),
            uploaded_generation: self.uploaded_generation.clone(),
        }
    }

    fn mouse_interaction(
        &self,
        _interaction: &Interaction,
        _bounds: Rectangle,
        _cursor: iced_core::mouse::Cursor,
    ) -> iced_core::mouse::Interaction {
        // NOTE: this gets overridden by the overlay widget in heatmap/widget.rs
        iced_core::mouse::Interaction::default()
    }
}

#[derive(Debug)]
pub struct Primitive {
    id: u64,
    camera: camera::Camera,
    params: ParamsUniform,

    overlays: Option<Arc<OverlayBuild>>,
    overlay_gen: u64,
    heatmap_upload: Option<(u64, HeatmapUpload)>,
    uploaded_generation: Arc<AtomicU64>,
}

impl shader::Primitive for Primitive {
    type Pipeline = Pipeline;

    fn prepare(
        &self,
        pipeline: &mut Pipeline,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        bounds: &Rectangle,
        viewport: &Viewport,
    ) {
        let cam_u = self
            .camera
            .to_uniform(*bounds, PixelRatio::from_product(viewport.scale_factor()));

        pipeline.prepare_scene(device, queue, self, cam_u);
    }

    fn draw(&self, pipeline: &Pipeline, pass: &mut wgpu::RenderPass<'_>) -> bool {
        if let Some(built) = &self.overlays {
            pipeline.draw_ordered(self.id, pass, built);
        }
        true
    }
}

impl shader::Pipeline for Pipeline {
    fn new(device: &wgpu::Device, queue: &wgpu::Queue, format: wgpu::TextureFormat) -> Pipeline {
        Self::new(device, queue, format)
    }

    fn trim(&mut self) {
        self.trim_pipeline_cache();
    }
}

fn next_scene_id() -> u64 {
    static NEXT_ID: AtomicU64 = AtomicU64::new(1);
    NEXT_ID.fetch_add(1, Ordering::Relaxed)
}

#[derive(Debug, Default)]
pub struct Interaction {
    pub last_bounds: Rectangle,
    pub kind: InteractionKind,
}

#[derive(Debug, Default)]
pub enum InteractionKind {
    #[default]
    None,
    Panning {
        last_position: iced::Point,
    },
}
