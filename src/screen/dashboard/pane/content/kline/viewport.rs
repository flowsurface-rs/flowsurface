use super::{DEFAULT_HORIZONTAL_OFFSET_UNITS, DEFAULT_HORIZONTAL_SPACING_PX};
use data::chart::Basis;
use data::chart::kline::viewport::{PrimaryViewportState, XAxis, YUnitRange};
use data::chart::kline::{
    HorizontalWorld, KlineData,
    composition::{ChartComposition, PanelId, PanelScaleMode},
};

pub(super) enum PausedHead {
    Time(XAxis),
    Tick {
        sequence: uuid::Uuid,
        point_count: usize,
    },
}

pub(super) struct ViewportState {
    pub(super) horizontal_world: HorizontalWorld,
    pub(super) primary: PrimaryViewportState,
    pub(super) primary_scale_inverted: bool,
    pub(super) indicator_y_ranges: PanelViewportStore,
    pub(super) plot_width: Option<f32>,
}

impl ViewportState {
    pub(super) fn set_panel_range(
        &mut self,
        composition: &ChartComposition,
        panel_id: PanelId,
        range: YUnitRange,
    ) -> bool {
        if !allows_panel_range(composition, panel_id) {
            return false;
        }
        if composition.primary_panel_id() == Some(panel_id) {
            self.primary.set_range(range)
        } else {
            self.indicator_y_ranges.set(panel_id, range)
        }
    }

    pub(super) fn reset_panel_range(
        &mut self,
        composition: &ChartComposition,
        panel_id: PanelId,
    ) -> bool {
        if !allows_panel_range(composition, panel_id) {
            return false;
        }
        if composition.primary_panel_id() == Some(panel_id) {
            self.primary.reset()
        } else {
            self.indicator_y_ranges.reset(panel_id)
        }
    }

    pub(super) fn toggle_primary_autoscale(&mut self, composition: &ChartComposition) -> bool {
        composition.primary_panel_id().is_some_and(|panel_id| {
            allows_panel_range(composition, panel_id) && self.primary.toggle()
        })
    }

    pub(super) fn reset_autoscale(&mut self) {
        self.primary.reset();
        self.indicator_y_ranges = PanelViewportStore::default();
    }

    pub(super) fn capture_paused_head(
        &self,
        basis: Basis,
        data: &KlineData,
        output_offset: i64,
    ) -> Option<PausedHead> {
        let series = data.series();
        let axis = XAxis::for_series(basis, series)?;
        let data_bounds = axis.data_bounds(series)?;
        let plot_width = self.plot_width.unwrap_or(1.0);
        if data.history_target().is_none()
            && !axis.is_latest_right_of_viewport(
                data_bounds,
                output_offset,
                self.horizontal_world,
                plot_width,
            )
        {
            return None;
        }

        match basis {
            Basis::Time(_) => Some(PausedHead::Time(axis)),
            Basis::Tick(_) => {
                let base = data.base_series()?;
                Some(PausedHead::Tick {
                    sequence: base.tick_drawing_sequence()?,
                    point_count: base.point_count(),
                })
            }
        }
    }

    pub(super) fn compensate_paused_head(
        &mut self,
        head: PausedHead,
        basis: Basis,
        data: &KlineData,
    ) -> bool {
        let delta = match head {
            PausedHead::Time(before) => {
                let Some(XAxis::Time { anchor: after, .. }) =
                    XAxis::for_series(basis, data.series())
                else {
                    return false;
                };
                before.unit_from_time(after)
            }
            PausedHead::Tick {
                sequence,
                point_count: before_count,
            } => {
                let Some(base) = data.base_series() else {
                    return false;
                };
                if base.tick_drawing_sequence() != Some(sequence) {
                    return false;
                }
                i64::try_from(base.point_count().saturating_sub(before_count)).unwrap_or(0)
            }
        };
        if delta <= 0 {
            return false;
        }

        self.horizontal_world = self
            .horizontal_world
            .with_offset(self.horizontal_world.offset() - delta as f32);
        true
    }
}

impl Default for ViewportState {
    fn default() -> Self {
        Self {
            horizontal_world: HorizontalWorld::new(
                DEFAULT_HORIZONTAL_SPACING_PX,
                DEFAULT_HORIZONTAL_OFFSET_UNITS,
            ),
            primary: PrimaryViewportState::Auto,
            primary_scale_inverted: false,
            indicator_y_ranges: PanelViewportStore::default(),
            plot_width: None,
        }
    }
}

#[derive(Default)]
pub(super) struct PanelViewportStore {
    values: Vec<(PanelId, YUnitRange)>,
}

impl PanelViewportStore {
    pub(super) fn as_slice(&self) -> &[(PanelId, YUnitRange)] {
        &self.values
    }

    pub(super) fn set(&mut self, panel_id: PanelId, range: YUnitRange) -> bool {
        if let Some((_, current)) = self
            .values
            .iter_mut()
            .find(|(current_id, _)| *current_id == panel_id)
        {
            if *current == range {
                return false;
            }

            *current = range;
            return true;
        }

        self.values.push((panel_id, range));
        true
    }

    pub(super) fn reset(&mut self, panel_id: PanelId) -> bool {
        let Some(index) = self
            .values
            .iter()
            .position(|(current_id, _)| *current_id == panel_id)
        else {
            return false;
        };

        self.values.remove(index);
        true
    }

    pub(super) fn retain(&mut self, mut should_retain: impl FnMut(PanelId) -> bool) {
        self.values.retain(|(panel_id, _)| should_retain(*panel_id));
    }
}

pub(super) fn allows_panel_range(composition: &ChartComposition, panel_id: PanelId) -> bool {
    composition.primary_panel_id() != Some(panel_id)
        || composition.panel_effective_scale_mode(panel_id) != Some(PanelScaleMode::PercentFromBase)
}
