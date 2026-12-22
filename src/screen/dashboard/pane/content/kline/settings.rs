use super::layout::IndicatorState;
use super::studies::StudyState;
use super::{ChartCommand, IndicatorInputCommand, IndicatorStyleCommand, Message as ChartMessage};
use crate::widget::chart::kline::{IndicatorPresentationContext, ResolvedIndicatorStyleSlot};
use crate::{
    split_column, style,
    theme::ThemeAccents,
    tooltip,
    widget::{
        classic_slider_row,
        inspector::{self, InspectorSection},
        series_editor::{self, SeriesStyleEntry},
        study_configurator as study, theme_color_control,
    },
};
use data::chart::kline::KlineData;
use data::chart::kline::footprint::{ClusterKind, ClusterScaling};
use data::chart::kline::indicators::{AvailabilityContext, all_indicators, unsupported_reason};
use data::chart::kline::{
    BaseSeriesSource, CandlestickColorSlot, CandlestickConfig, ChartOptions, FootprintConfig,
    FootprintImbalanceConfig, FootprintPocColorConfig, FootprintPocColorSlot, FootprintPocConfig,
    IndicatorAuthor, IndicatorConfig, IndicatorId, IndicatorOutputRef, IndicatorSetting,
    IndicatorSettingControl, IndicatorSettingValue, IndicatorSettingsContext,
    IndicatorStyleOverrides, KlineStudy, KlineStudyId, LegendVisibility, LineStrokeStyle,
    MAX_CANDLESTICK_OPACITY_PERCENT, MAX_LINE_WIDTH, MIN_CANDLESTICK_OPACITY_PERCENT,
    MIN_LINE_WIDTH, MarkKind, ThemeAccent,
};
use data::config::theme::{ThemeColor, ThemeColorShade};
use exchange::{TickerInfo, UnixMs};
use iced::{
    Alignment, Element, Length,
    widget::{
        button, checkbox, column, pick_list, radio, row, space, text, text_input,
        tooltip::Position as TooltipPosition,
    },
};
use std::fmt::{Display, Formatter};

pub(super) struct SettingsContext<'a> {
    pub(super) basis: data::chart::Basis,
    pub(super) options: &'a ChartOptions,
    pub(super) data: &'a KlineData,
    pub(super) indicators: &'a IndicatorState,
    pub(super) studies: &'a StudyState,
    pub(super) trade_data_enabled: bool,
}

impl<'a> SettingsContext<'a> {
    pub(super) fn new(
        basis: data::chart::Basis,
        options: &'a ChartOptions,
        data: &'a KlineData,
        indicators: &'a IndicatorState,
        studies: &'a StudyState,
        trade_data_enabled: bool,
    ) -> Self {
        Self {
            basis,
            options,
            data,
            indicators,
            studies,
            trade_data_enabled,
        }
    }

    fn presentation(&self) -> IndicatorPresentationContext {
        self.indicators.presentation_context()
    }

    fn series_style_entry(&self, ticker: TickerInfo) -> Option<SeriesStyleEntry> {
        self.data
            .series()
            .iter()
            .find(|series| series.ticker_info == ticker)
            .map(|series| SeriesStyleEntry {
                ticker: series.ticker_info,
                color: series.color(),
                line_width: series.line_width(),
                stroke_style: series.stroke_style(),
            })
    }

    fn indicator_composition_settings(
        &self,
        id: data::chart::kline::IndicatorInstanceId,
    ) -> IndicatorCompositionSettings {
        IndicatorCompositionSettings {
            source_settings: self.indicator_source_settings(id),
        }
    }

    fn indicator_source_settings(
        &self,
        id: data::chart::kline::IndicatorInstanceId,
    ) -> Vec<IndicatorSourceSetting> {
        let Some(instance) = self.indicators.indicator(id) else {
            return Vec::new();
        };

        instance
            .kind
            .definition()
            .source_inputs
            .iter()
            .map(|input| {
                let (selected, choices) = if let Some(source) =
                    instance.source_bindings.get(&input.id)
                {
                    let Some(source_instance) = self.indicators.indicator(source.instance_id)
                    else {
                        return IndicatorSourceSetting {
                            input_id: input.id.clone(),
                            label: input.label.clone(),
                            selected: None,
                            choices: Vec::new(),
                        };
                    };
                    let choices = source_instance
                        .kind
                        .output_channels()
                        .iter()
                        .filter(|output| {
                            source_instance
                                .kind
                                .definition()
                                .sourceable_numeric_output(&output.id)
                                .is_some()
                        })
                        .map(|output| IndicatorSourceChoice {
                            label: format!(
                                "{} · {}",
                                source_instance.kind.definition().display_name,
                                output.label
                            ),
                            selection: IndicatorSourceSelection::Indicator(
                                IndicatorOutputRef::new(source.instance_id, output.id.clone()),
                            ),
                        })
                        .collect::<Vec<_>>();
                    let selected = choices
                        .iter()
                        .find(|choice| {
                            choice.selection == IndicatorSourceSelection::Indicator(source.clone())
                        })
                        .cloned();
                    (selected, choices)
                } else {
                    let mut choices = vec![IndicatorSourceChoice {
                        label: format!("{} (default)", input.default_label),
                        selection: IndicatorSourceSelection::Declared,
                    }];
                    choices.extend(
                        BaseSeriesSource::ALL
                            .into_iter()
                            .filter(|source| source.label() != input.default_label.as_str())
                            .map(|source| IndicatorSourceChoice {
                                label: source.label().to_owned(),
                                selection: IndicatorSourceSelection::Base(source),
                            }),
                    );
                    let selected = choices
                        .iter()
                        .find(
                            |choice| match instance.base_source_selections.get(&input.id) {
                                Some(source) => {
                                    choice.selection == IndicatorSourceSelection::Base(*source)
                                }
                                None => choice.selection == IndicatorSourceSelection::Declared,
                            },
                        )
                        .cloned();
                    (selected, choices)
                };

                IndicatorSourceSetting {
                    input_id: input.id.clone(),
                    label: input.label.clone(),
                    selected,
                    choices,
                }
            })
            .collect()
    }

    fn indicator_attachment_choices(
        &self,
        source_id: data::chart::kline::IndicatorInstanceId,
    ) -> Vec<IndicatorAttachmentChoice> {
        let Some(source_instance) = self.indicators.indicator(source_id) else {
            return Vec::new();
        };
        let Some(source_panel_id) = self.indicators.composition.indicator_panel_id(source_id)
        else {
            return Vec::new();
        };
        if self
            .indicators
            .composition
            .panel(source_panel_id)
            .is_none_or(|panel| {
                panel.presentation != data::chart::kline::composition::PanelPresentation::Plot
            })
        {
            return Vec::new();
        }
        let source_output = source_instance
            .kind
            .output_channels()
            .iter()
            .filter(|output| {
                source_instance
                    .kind
                    .definition()
                    .sourceable_numeric_output(&output.id)
                    .is_some()
            })
            .find(|output| output.id == "value")
            .or_else(|| {
                source_instance
                    .kind
                    .output_channels()
                    .iter()
                    .find(|output| {
                        source_instance
                            .kind
                            .definition()
                            .sourceable_numeric_output(&output.id)
                            .is_some()
                    })
            });
        let Some(source_output) = source_output else {
            return Vec::new();
        };

        all_indicators()
            .into_iter()
            .filter(|kind| {
                unsupported_reason(
                    kind,
                    AvailabilityContext {
                        basis: self.basis,
                        base_ticker: self.data.base_ticker(),
                    },
                )
                .is_none()
                    && kind
                        .definition()
                        .source_inputs
                        .iter()
                        .filter(|input| input.allow_indicator)
                        .count()
                        == 1
                    && matches!(
                        kind.default_view(),
                        data::chart::kline::IndicatorPanelRecipe::Plot { .. }
                    )
                    && kind.definition().has_numeric_plot_layers()
            })
            .filter_map(|kind| {
                let input_id = kind
                    .definition()
                    .source_inputs
                    .iter()
                    .find(|input| input.allow_indicator)?
                    .id
                    .clone();
                Some(IndicatorAttachmentChoice {
                    label: kind.definition().display_name.clone(),
                    kind,
                    input_id,
                    source: IndicatorOutputRef::new(source_id, source_output.id.clone()),
                })
            })
            .collect()
    }
}

pub(super) enum InspectorEffect {
    None,
    Command(ChartCommand),
    OpenUrl(String),
    ScrollWidgets(Vec<(iced::widget::Id, f32)>),
}

impl InspectorState {
    pub(super) fn has_contextual_target(&self) -> bool {
        !matches!(self.target, SettingsTarget::Main)
    }

    pub(super) fn close_contextual_settings(&mut self) {
        self.set_target(SettingsTarget::Main);
    }

    pub(super) fn is_confirming_reset(&self) -> bool {
        self.reset_confirmation.is_some()
    }

    pub(super) fn dismiss_reset_confirmation(&mut self) -> bool {
        if self.reset_confirmation.is_none() {
            return false;
        }

        self.cancel_reset_confirmation();
        true
    }

    pub(super) fn open_candlestick(&mut self) {
        self.set_target(SettingsTarget::Candlestick);
    }

    pub(super) fn open_series(&mut self, ticker: TickerInfo) {
        self.set_target(SettingsTarget::Series(ticker));
    }

    pub(super) fn open_footprint(&mut self) {
        self.set_target(SettingsTarget::Footprint);
    }

    pub(super) fn open_indicator(
        &mut self,
        instance_id: data::chart::kline::IndicatorInstanceId,
        indicator: IndicatorId,
    ) {
        let mut modal: IndicatorSettingsState = IndicatorSettingsState::new(instance_id, indicator);
        modal.select_tab(self.target.selected_tab());
        self.set_target(SettingsTarget::Indicator(modal));
    }

    pub(super) fn open_study(&mut self, study_id: KlineStudyId) {
        let mut modal = StudySettingsState::new(study_id);
        modal.select_tab(self.target.selected_tab());
        self.set_target(SettingsTarget::Study(modal));
    }
}

#[derive(Debug, Clone)]
pub enum Message {
    ResetRequested(ResetScope),
    ResetConfirmed,
    ResetCancelled,
    ClusterKindSelected(ClusterKind),
    ClusterScalingSelected(ClusterScaling),
    FootprintImbalanceConfigChanged(FootprintImbalanceConfig),
    FootprintPocConfigChanged(FootprintPocConfig),
    ToggleJumpToDate,
    Picker(
        PickerField,
        data::UserTimezone,
        crate::widget::date_time_picker::Message,
    ),
    TradeDataEnabledChanged(bool),
    LegendVisibilityChanged(LegendVisibility),
    ResetFootprintSettings,
    ResetSeriesSettings(TickerInfo),
    ResetStudyInputs(KlineStudyId),
    ResetStudyStyle(KlineStudyId),
    StudyTabSelected(inspector::InspectorTab),
    Study(study::StudyUpdate),
    Indicator {
        instance_id: data::chart::kline::IndicatorInstanceId,
        message: IndicatorIdSettingsMessage,
    },
    CandlestickSettings(CandlestickSettingsMessage),
    SeriesEditor(series_editor::Message),
}

fn settings_row<'a, M>(label: &'a str, control: impl Into<Element<'a, M>>) -> Element<'a, M>
where
    M: 'a,
{
    inspector::setting_section(label, control)
        .with_modal_container()
        .into_element()
}

#[derive(Debug, Clone)]
pub enum IndicatorIdSettingsMessage {
    TabSelected(inspector::InspectorTab),
    OpenExternalUrl(String),
    InputChanged {
        id: String,
        value: String,
        config: Option<IndicatorConfig>,
    },
    DataConfig(IndicatorConfig),
    AddOnSource(IndicatorAttachmentChoice),
    SourceSelected {
        input_id: String,
        selection: IndicatorSourceSelection,
    },
    Mark(MarkKind),
    Color {
        slot: String,
        accent: Option<ThemeAccent>,
        shade: ThemeColorShade,
    },
    FillVisible(bool),
    LineWidth {
        slot: String,
        width: u8,
    },
    StrokeStyle {
        slot: String,
        stroke_style: LineStrokeStyle,
    },
    ResetInputs,
    ResetStyle,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndicatorAttachmentChoice {
    pub(super) label: String,
    pub(super) kind: IndicatorId,
    pub(super) input_id: String,
    pub(super) source: IndicatorOutputRef,
}

impl Display for IndicatorAttachmentChoice {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.label)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct IndicatorSourceChoice {
    label: String,
    selection: IndicatorSourceSelection,
}

impl Display for IndicatorSourceChoice {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.label)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IndicatorSourceSelection {
    Declared,
    Base(BaseSeriesSource),
    Indicator(IndicatorOutputRef),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct IndicatorSourceSetting {
    input_id: String,
    label: String,
    selected: Option<IndicatorSourceChoice>,
    choices: Vec<IndicatorSourceChoice>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
struct IndicatorCompositionSettings {
    source_settings: Vec<IndicatorSourceSetting>,
}

#[derive(Debug, Clone, PartialEq)]
struct IndicatorSettingsState {
    instance_id: data::chart::kline::IndicatorInstanceId,
    indicator: data::chart::kline::IndicatorId,
    tab: inspector::InspectorTab,
    input_drafts: Vec<(String, String)>,
}

impl IndicatorSettingsState {
    fn new(
        instance_id: data::chart::kline::IndicatorInstanceId,
        indicator: data::chart::kline::IndicatorId,
    ) -> Self {
        Self {
            instance_id,
            indicator,
            tab: inspector::InspectorTab::Inputs,
            input_drafts: Vec::new(),
        }
    }

    fn instance_id(&self) -> data::chart::kline::IndicatorInstanceId {
        self.instance_id
    }

    fn indicator(&self) -> data::chart::kline::IndicatorId {
        self.indicator.clone()
    }

    fn tab(&self) -> inspector::InspectorTab {
        self.tab
    }

    fn select_tab(&mut self, tab: inspector::InspectorTab) {
        self.tab = tab;
    }

    fn input_draft(&self, setting_id: &str) -> Option<&str> {
        self.input_drafts
            .iter()
            .find_map(|(id, value)| (id == setting_id).then_some(value.as_str()))
    }

    fn set_input_draft(&mut self, setting_id: impl Into<String>, value: String) {
        let setting_id = setting_id.into();
        if let Some((_, draft)) = self
            .input_drafts
            .iter_mut()
            .find(|(id, _)| *id == setting_id)
        {
            *draft = value;
        } else {
            self.input_drafts.push((setting_id, value));
        }
    }

    fn clear_input_drafts(&mut self) {
        self.input_drafts.clear();
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct StudySettingsState {
    study_id: KlineStudyId,
    tab: inspector::InspectorTab,
}

impl StudySettingsState {
    fn new(study_id: KlineStudyId) -> Self {
        Self {
            study_id,
            tab: inspector::InspectorTab::Inputs,
        }
    }

    fn study_id(&self) -> KlineStudyId {
        self.study_id
    }

    fn tab(&self) -> inspector::InspectorTab {
        self.tab
    }

    fn select_tab(&mut self, tab: inspector::InspectorTab) {
        self.tab = tab;
    }
}

fn kline_indicator_cfg_view<'a>(
    modal: &'a IndicatorSettingsState,
    data_config: Option<IndicatorConfig>,
    composition: IndicatorCompositionSettings,
    basis: data::chart::Basis,
    input_coverage: data::chart::kline::IndicatorInputCoverage,
    style_config: IndicatorStyleOverrides,
    mark: Option<MarkKind>,
    active_style_slots: Vec<ResolvedIndicatorStyleSlot>,
    unavailable_marks: Vec<MarkKind>,
    theme_accents: ThemeAccents,
) -> (inspector::InspectorTab, Element<'a, Message>) {
    let indicator = modal.indicator();
    let instance_id = modal.instance_id();
    let definition = indicator.definition();
    let author = definition.author.clone();
    let description = definition.description.clone();
    let source = definition.source.clone();

    let mark_section =
        indicator_mark_section(instance_id, indicator.clone(), mark, &unavailable_marks);
    let channel_style_section = indicator_channel_style_section(
        instance_id,
        indicator.clone(),
        style_config,
        active_style_slots,
        theme_accents,
    );

    let input_content = data_config.and_then(|config| {
        let settings = config
            .clone()
            .settings_for(
                &indicator,
                IndicatorSettingsContext {
                    basis,
                    input_coverage: input_coverage.clone(),
                },
            )
            .unwrap_or_default();
        indicator_settings_content(settings, &composition, config, &indicator, modal)
    });
    let mut style_sections = Vec::new();
    if let Some(mark_section) = mark_section {
        style_sections.push(mark_section.into_element());
    }
    style_sections.extend(channel_style_section);
    let style_content = if style_sections.is_empty() {
        None
    } else {
        Some(
            column(style_sections)
                .spacing(inspector::MODAL_SECTION_SPACING)
                .into(),
        )
    };

    inspector::tabbed_content(
        modal.tab(),
        move |tab| Message::Indicator {
            instance_id,
            message: IndicatorIdSettingsMessage::TabSelected(tab),
        },
        [
            (inspector::InspectorTab::Inputs, input_content),
            (inspector::InspectorTab::Style, style_content),
            (
                inspector::InspectorTab::Source,
                indicator_source_section(instance_id, author, description, source),
            ),
        ],
    )
}

fn indicator_source_section<'a>(
    instance_id: data::chart::kline::IndicatorInstanceId,
    author: Option<IndicatorAuthor>,
    description: Option<String>,
    source: Option<String>,
) -> Option<Element<'a, Message>> {
    if author.is_none() && description.is_none() && source.is_none() {
        return None;
    }

    let author = author
        .map(|author| indicator_external_link(instance_id, author.name, author.url))
        .unwrap_or_else(|| {
            text("Not provided")
                .style(style::text_color::secondary)
                .into()
        });

    let description = text(description.unwrap_or_else(|| "Not provided".to_owned()))
        .style(style::text_color::secondary);

    let source = source
        .map(|source| indicator_external_link(instance_id, source.clone(), source))
        .unwrap_or_else(|| {
            text("Closed-source or not provided")
                .style(style::text_color::secondary)
                .into()
        });

    Some(
        column![
            inspector::setting_section("Author", author)
                .with_modal_container()
                .into_element(),
            inspector::setting_section("Description", description)
                .with_modal_container()
                .into_element(),
            inspector::setting_section("Source", source)
                .with_modal_container()
                .into_element(),
        ]
        .spacing(inspector::MODAL_SECTION_SPACING)
        .into(),
    )
}

fn indicator_external_link<'a>(
    instance_id: data::chart::kline::IndicatorInstanceId,
    label: String,
    url: String,
) -> Element<'a, Message> {
    button(
        row![
            text(label).style(style::text_color::secondary),
            style::icon_text(style::Icon::ExternalLink, 12).style(style::text_color::secondary),
        ]
        .spacing(4)
        .align_y(Alignment::Center),
    )
    .padding(0)
    .style(style::button::text_link)
    .on_press(Message::Indicator {
        instance_id,
        message: IndicatorIdSettingsMessage::OpenExternalUrl(url),
    })
    .into()
}

fn indicator_settings_content<'a>(
    settings: Vec<IndicatorSetting>,
    composition: &IndicatorCompositionSettings,
    config: IndicatorConfig,
    indicator: &IndicatorId,
    modal: &'a IndicatorSettingsState,
) -> Option<Element<'a, Message>> {
    let mut inputs = Vec::new();
    for source_setting in &composition.source_settings {
        let section = if source_setting.choices.is_empty() {
            inspector::setting_section(source_setting.label.clone(), text("Unavailable"))
        } else {
            let instance_id = modal.instance_id();
            let input_id = source_setting.input_id.clone();
            let picker = pick_list(
                source_setting.choices.clone(),
                source_setting.selected.clone(),
                move |choice| Message::Indicator {
                    instance_id,
                    message: IndicatorIdSettingsMessage::SourceSelected {
                        input_id: input_id.clone(),
                        selection: choice.selection.clone(),
                    },
                },
            )
            .width(Length::Fill);
            inspector::setting_section(source_setting.label.clone(), picker)
        };
        inputs.push(inspector::modal_container(section.into_element()));
    }
    let mut grouped_settings: Option<(String, Vec<Element<'a, Message>>)> = None;

    for setting in settings {
        let group = setting.group.clone();
        let section = indicator_setting_view(config.clone(), indicator.clone(), setting, modal)
            .into_element();

        match group {
            Some(group) => {
                if let Some((active_group, sections)) = grouped_settings.as_mut()
                    && *active_group == group
                {
                    sections.push(section);
                    continue;
                }

                if let Some((_, sections)) = grouped_settings.take() {
                    inputs.push(inspector::modal_container(column(sections).spacing(12)));
                }
                grouped_settings = Some((group, vec![section]));
            }
            None => {
                if let Some((_, sections)) = grouped_settings.take() {
                    inputs.push(inspector::modal_container(column(sections).spacing(12)));
                }
                inputs.push(inspector::modal_container(section));
            }
        }
    }

    if let Some((_, sections)) = grouped_settings {
        inputs.push(inspector::modal_container(column(sections).spacing(12)));
    }

    if inputs.is_empty() {
        None
    } else {
        Some(
            column(inputs)
                .spacing(inspector::MODAL_SECTION_SPACING)
                .into(),
        )
    }
}

fn indicator_setting_view<'a>(
    config: IndicatorConfig,
    indicator: IndicatorId,
    setting: IndicatorSetting,
    modal: &'a IndicatorSettingsState,
) -> InspectorSection<'a, Message> {
    let IndicatorSetting {
        id,
        label,
        tooltip,
        value,
        control,
        ..
    } = setting;
    let id = id.to_owned();
    let instance_id = modal.instance_id();
    match (control, value) {
        (IndicatorSettingControl::SliderI64 { min, max }, IndicatorSettingValue::I64(value)) => {
            let placeholder = input_limits_placeholder(min, max);
            let min = min.unwrap_or(i64::MIN);
            let max = max.unwrap_or(i64::MAX);
            let input_value = modal
                .input_draft(&id)
                .map(str::to_owned)
                .unwrap_or_else(|| value.to_string());
            let is_valid = input_value
                .parse::<i64>()
                .is_ok_and(|value| (min..=max).contains(&value));
            let setting_indicator = indicator.clone();
            let input = text_input(&placeholder, &input_value)
                .on_input(move |value| {
                    indicator_input_message(
                        instance_id,
                        setting_indicator.clone(),
                        config.clone(),
                        id.clone(),
                        value,
                        move |value| {
                            value
                                .parse::<i64>()
                                .ok()
                                .filter(|value| (min..=max).contains(value))
                                .map(IndicatorSettingValue::I64)
                        },
                    )
                })
                .style(move |theme, status| style::validated_text_input(theme, status, is_valid))
                .width(Length::Fill);

            indicator_setting_section(label, tooltip, input)
        }
        (
            IndicatorSettingControl::SliderF64 { min, max, step },
            IndicatorSettingValue::F64(value),
        ) => {
            let placeholder = input_limits_placeholder(min, max);
            let min = min.unwrap_or(value - 1.0);
            let max = max.unwrap_or(value + 1.0);
            let input_value = modal
                .input_draft(&id)
                .map(str::to_owned)
                .unwrap_or_else(|| format_indicator_value(value, step));
            let is_valid = input_value
                .parse::<f64>()
                .is_ok_and(|value| value.is_finite() && (min..=max).contains(&value));
            let setting_indicator = indicator.clone();
            let input = text_input(&placeholder, &input_value)
                .on_input(move |value| {
                    indicator_input_message(
                        instance_id,
                        setting_indicator.clone(),
                        config.clone(),
                        id.clone(),
                        value,
                        move |value| {
                            value
                                .parse::<f64>()
                                .ok()
                                .filter(|value| value.is_finite() && (min..=max).contains(value))
                                .map(IndicatorSettingValue::F64)
                        },
                    )
                })
                .style(move |theme, status| style::validated_text_input(theme, status, is_valid))
                .width(Length::Fill);

            indicator_setting_section(label, tooltip, input)
        }
        (IndicatorSettingControl::Toggle, IndicatorSettingValue::Bool(value)) => {
            let setting_indicator = indicator.clone();
            let toggle = checkbox(value).on_toggle(move |value| {
                indicator_setting_message(
                    instance_id,
                    setting_indicator.clone(),
                    config.clone(),
                    id.clone(),
                    IndicatorSettingValue::Bool(value),
                )
            });

            indicator_setting_section(label, tooltip, toggle)
        }
        (IndicatorSettingControl::Color, IndicatorSettingValue::Color(value)) => {
            let input_value = modal
                .input_draft(&id)
                .map(str::to_owned)
                .unwrap_or_else(|| format_indicator_color(value));
            let is_valid = parse_indicator_color(&input_value).is_some();
            let setting_indicator = indicator.clone();
            let input = text_input("", &input_value)
                .on_input(move |value| {
                    indicator_input_message(
                        instance_id,
                        setting_indicator.clone(),
                        config.clone(),
                        id.clone(),
                        value,
                        |value| parse_indicator_color(value).map(IndicatorSettingValue::Color),
                    )
                })
                .style(move |theme, status| style::validated_text_input(theme, status, is_valid))
                .width(Length::Fill);

            indicator_setting_section(label, tooltip, input)
        }
        (IndicatorSettingControl::Text, IndicatorSettingValue::Text(value)) => {
            let input_value = modal.input_draft(&id).map(str::to_owned).unwrap_or(value);
            let setting_indicator = indicator.clone();
            let input = text_input("", &input_value)
                .on_input(move |value| {
                    indicator_input_message(
                        instance_id,
                        setting_indicator.clone(),
                        config.clone(),
                        id.clone(),
                        value,
                        |value| Some(IndicatorSettingValue::Text(value.to_owned())),
                    )
                })
                .width(Length::Fill);

            indicator_setting_section(label, tooltip, input)
        }
        (IndicatorSettingControl::Choices(choices), value @ IndicatorSettingValue::Choice(_)) => {
            let selected = value.as_text().unwrap_or_default().to_owned();
            if choices.len() > 3 {
                let selected_choice = choices.iter().find(|choice| choice.id == selected).cloned();
                let picker = pick_list(choices, selected_choice, move |choice| {
                    let value = setting_choice_value(&choice);
                    indicator_setting_message(
                        instance_id,
                        indicator.clone(),
                        config.clone(),
                        id.clone(),
                        value,
                    )
                })
                .width(Length::Fill);

                return indicator_setting_section(label, tooltip, picker);
            }

            let mut controls = column![].spacing(4);
            let selected_choice = choices.iter().position(|choice| choice.id == selected);
            for (choice_index, choice) in choices.into_iter().enumerate() {
                let setting_config = config.clone();
                let setting_indicator = indicator.clone();
                let value = setting_choice_value(&choice);
                let label_text = choice.label.clone();
                let setting_id = id.clone();
                controls = controls.push(radio(
                    label_text,
                    choice_index,
                    selected_choice,
                    move |_| {
                        indicator_setting_message(
                            instance_id,
                            setting_indicator.clone(),
                            setting_config.clone(),
                            setting_id.clone(),
                            value.clone(),
                        )
                    },
                ));
            }

            indicator_setting_section(label, tooltip, controls)
        }
        _ => indicator_setting_section(label, tooltip, text("")),
    }
}

fn indicator_tooltip<'a, Message: 'a>(
    content: impl Into<Element<'a, Message>>,
    tooltip: String,
    position: iced::widget::tooltip::Position,
) -> Element<'a, Message> {
    iced::widget::tooltip(
        content,
        iced::widget::container(iced::widget::text(tooltip))
            .style(style::tooltip)
            .padding(8),
        position,
    )
    .into()
}

fn indicator_setting_section<'a>(
    label: String,
    tooltip_text: Option<String>,
    control: impl Into<Element<'a, Message>>,
) -> InspectorSection<'a, Message> {
    let title: Element<'a, Message> = match tooltip_text {
        Some(tooltip_text) => row![
            crate::widget::text::body(label),
            indicator_tooltip(
                button(text("i").size(crate::style::text_size::SMALL).center())
                    .style(style::button::tooltip_indicator)
                    .padding(0)
                    .width(16)
                    .height(16),
                tooltip_text,
                TooltipPosition::Right,
            ),
        ]
        .spacing(4)
        .align_y(Alignment::Center)
        .into(),
        None => crate::widget::text::body(label).into(),
    };

    InspectorSection::new(title, iced::widget::container(control).width(Length::Fill))
}

fn format_indicator_value(value: f64, step: f64) -> String {
    let precision = step
        .to_string()
        .split_once('.')
        .map_or(0, |(_, decimals)| decimals.len());
    format!("{value:.precision$}")
}

fn input_limits_placeholder<T: Display>(min: Option<T>, max: Option<T>) -> String {
    match (min, max) {
        (Some(min), Some(max)) => format!("{min}-{max}"),
        (Some(min), None) => format!("{min}-"),
        (None, Some(max)) => format!("-{max}"),
        (None, None) => String::new(),
    }
}

fn format_indicator_color(value: u32) -> String {
    format!("#{value:08X}")
}

fn parse_indicator_color(value: &str) -> Option<u32> {
    let value = value.strip_prefix('#').unwrap_or(value);
    (value.len() == 8)
        .then(|| u32::from_str_radix(value, 16).ok())
        .flatten()
}

fn setting_choice_value(
    choice: &data::chart::kline::IndicatorSettingChoice,
) -> IndicatorSettingValue {
    IndicatorSettingValue::Choice(choice.id.clone())
}

fn indicator_input_message(
    instance_id: data::chart::kline::IndicatorInstanceId,
    indicator: IndicatorId,
    config: IndicatorConfig,
    id: String,
    value: String,
    parse_value: impl Fn(&str) -> Option<IndicatorSettingValue>,
) -> Message {
    let config =
        parse_value(&value).and_then(|value| config.with_setting_for(&indicator, &id, value));
    Message::Indicator {
        instance_id,
        message: IndicatorIdSettingsMessage::InputChanged { id, value, config },
    }
}

fn indicator_setting_message(
    instance_id: data::chart::kline::IndicatorInstanceId,
    indicator: IndicatorId,
    config: IndicatorConfig,
    id: String,
    value: IndicatorSettingValue,
) -> Message {
    let config = config
        .with_setting_for(&indicator, &id, value)
        .expect("indicator setting schema must match its configuration");
    Message::Indicator {
        instance_id,
        message: IndicatorIdSettingsMessage::DataConfig(config),
    }
}

fn indicator_channel_style_section<'a>(
    instance_id: data::chart::kline::IndicatorInstanceId,
    indicator: IndicatorId,
    style_config: IndicatorStyleOverrides,
    active_style_slots: Vec<ResolvedIndicatorStyleSlot>,
    theme_accents: ThemeAccents,
) -> Option<Element<'a, Message>> {
    let fill_style_slots = indicator
        .fill_specs()
        .iter()
        .flat_map(|fill| {
            std::iter::once(fill.color_slot.as_str())
                .chain(fill.true_color_slot.as_deref())
                .chain(fill.false_color_slot.as_deref())
        })
        .collect::<Vec<_>>();
    let mut sections = Vec::new();
    let mut fill_sections = Vec::new();
    let mut fill_section_index = None;

    for spec in indicator
        .color_specs()
        .iter()
        .filter(|spec| active_style_slots.iter().any(|slot| slot.id == spec.id))
    {
        let controls = indicator_style_controls(
            instance_id,
            spec,
            &style_config,
            &active_style_slots,
            theme_accents,
        );
        if fill_style_slots.iter().any(|slot| *slot == spec.id) {
            fill_section_index.get_or_insert(sections.len());
            fill_sections.push((spec.label.clone(), controls));
        } else {
            sections.push(settings_row(&spec.label, controls));
        }
    }

    if !fill_style_slots.is_empty() {
        let fill_title = checkbox(style_config.fill_visible)
            .label("Background fill")
            .spacing(8)
            .text_size(crate::style::text_size::SECTION)
            .on_toggle(move |visible| Message::Indicator {
                instance_id,
                message: IndicatorIdSettingsMessage::FillVisible(visible),
            })
            .width(Length::Fill);
        let fill_section = if style_config.fill_visible && !fill_sections.is_empty() {
            let setting = if fill_sections.len() == 1 {
                fill_sections
                    .into_iter()
                    .next()
                    .expect("fill section must contain its style controls")
                    .1
            } else {
                column(fill_sections.into_iter().map(|(label, controls)| {
                    InspectorSection::new(crate::widget::text::body(label), controls).into_element()
                }))
                .spacing(inspector::MODAL_SECTION_SPACING)
                .into()
            };
            InspectorSection::new(fill_title, setting)
                .with_modal_container()
                .into_element()
        } else {
            inspector::modal_container(fill_title)
        };
        sections.insert(fill_section_index.unwrap_or(sections.len()), fill_section);
    }

    if sections.is_empty() {
        None
    } else {
        Some(
            column(sections)
                .spacing(inspector::MODAL_SECTION_SPACING)
                .into(),
        )
    }
}

fn indicator_style_controls<'a>(
    instance_id: data::chart::kline::IndicatorInstanceId,
    spec: &data::chart::kline::IndicatorColorSpec,
    style_config: &IndicatorStyleOverrides,
    active_style_slots: &[ResolvedIndicatorStyleSlot],
    theme_accents: ThemeAccents,
) -> Element<'a, Message> {
    let selected = style_config
        .color(&spec.id)
        .unwrap_or_else(|| spec.default_color());
    let color_slot = spec.id.to_owned();
    let shade_slot = color_slot.clone();
    let send_color = move |accent| Message::Indicator {
        instance_id,
        message: IndicatorIdSettingsMessage::Color {
            slot: color_slot.clone(),
            accent,
            shade: selected.shade,
        },
    };
    let color_choices = theme_color_control(selected, theme_accents, send_color);
    let shade_picklist = pick_list(ThemeColorShade::ALL, Some(selected.shade), move |shade| {
        Message::Indicator {
            instance_id,
            message: IndicatorIdSettingsMessage::Color {
                slot: shade_slot.clone(),
                accent: selected.accent,
                shade,
            },
        }
    })
    .width(Length::Fill);

    let mut controls = column![color_choices].width(Length::Fill).spacing(4);

    let has_line_style = active_style_slots
        .iter()
        .find(|slot| slot.id == spec.id)
        .is_some_and(|slot| slot.supports_line_styling);
    if has_line_style {
        let slot = spec.id.to_owned();
        let width_slot = slot.clone();
        let stroke_slot = slot.clone();
        let width_slider = classic_slider_row(
            Some(text("Width")),
            MIN_LINE_WIDTH..=MAX_LINE_WIDTH,
            style_config
                .line_width(&width_slot)
                .unwrap_or(MIN_LINE_WIDTH),
            move |width| Message::Indicator {
                instance_id,
                message: IndicatorIdSettingsMessage::LineWidth {
                    slot: width_slot.clone(),
                    width,
                },
            },
            |value| value.to_string(),
            Some(1),
        );
        let stroke_picker = pick_list(
            LineStrokeStyle::ALL,
            Some(style_config.stroke_style(&stroke_slot).unwrap_or_default()),
            move |stroke_style| Message::Indicator {
                instance_id,
                message: IndicatorIdSettingsMessage::StrokeStyle {
                    slot: stroke_slot.clone(),
                    stroke_style,
                },
            },
        )
        .width(Length::Fill);

        controls = controls
            .push(
                row![shade_picklist, stroke_picker]
                    .width(Length::Fill)
                    .spacing(4),
            )
            .push(width_slider);
    } else {
        controls = controls.push(shade_picklist);
    }

    controls.into()
}

fn indicator_mark_section<'a>(
    instance_id: data::chart::kline::IndicatorInstanceId,
    indicator: IndicatorId,
    mark: Option<MarkKind>,
    unavailable_marks: &[MarkKind],
) -> Option<InspectorSection<'a, Message>> {
    let mut selectable_mark_specs: Vec<&data::chart::kline::IndicatorMarkSpec> = Vec::new();
    for spec in indicator.mark_specs() {
        if unavailable_marks.contains(&spec.mark)
            || selectable_mark_specs
                .iter()
                .any(|candidate| candidate.mark == spec.mark)
        {
            continue;
        }
        selectable_mark_specs.push(spec);
    }
    if selectable_mark_specs.len() < 2 {
        return None;
    }

    let selected = mark
        .filter(|mark| selectable_mark_specs.iter().any(|spec| spec.mark == *mark))
        .or_else(|| selectable_mark_specs.first().map(|spec| spec.mark));
    let send_mark = move |value| Message::Indicator {
        instance_id,
        message: IndicatorIdSettingsMessage::Mark(value),
    };
    let controls = selectable_mark_specs
        .into_iter()
        .map(|spec| radio(spec.label.clone(), spec.mark, selected, send_mark).into());

    Some(
        InspectorSection::titled("Display mark", column(controls).spacing(4))
            .with_modal_container(),
    )
}

#[derive(Debug, Clone, Copy)]
pub enum CandlestickSettingsMessage {
    Config(CandlestickConfig),
    Mark(MarkKind),
    Reset,
}

fn footprint_section(config: FootprintConfig) -> Element<'static, Message> {
    let cluster_picklist = pick_list(ClusterKind::ALL, Some(config.cluster_kind), move |kind| {
        Message::ClusterKindSelected(kind)
    });

    let scaling_picklist = pick_list(
        ClusterScaling::ALL,
        Some(config.cluster_scaling),
        Message::ClusterScalingSelected,
    );
    let scaling = if let ClusterScaling::Hybrid { weight } = config.cluster_scaling {
        column![
            scaling_picklist,
            classic_slider_row(
                Some(text("Visible-range weight")),
                0.0..=1.0,
                weight,
                move |weight| Message::ClusterScalingSelected(ClusterScaling::Hybrid { weight }),
                |weight| format!("{:.0}%", weight * 100.0),
                Some(0.05),
            ),
            text("Blend visible-range and per-candle scaling"),
        ]
        .spacing(8)
    } else {
        column![scaling_picklist].spacing(8)
    };

    column![
        InspectorSection::titled("Cluster type", cluster_picklist)
            .with_modal_container()
            .into_element(),
        InspectorSection::titled("Cluster scaling", scaling)
            .with_modal_container()
            .into_element(),
    ]
    .spacing(inspector::MODAL_SECTION_SPACING)
    .into()
}

fn footprint_poc_section(
    config: FootprintPocConfig,
    trade_data_enabled: bool,
    theme_accents: ThemeAccents,
) -> Element<'static, Message> {
    let visibility = tooltip(
        study::poc_line_controls(
            config.show_poc,
            config.show_npoc,
            trade_data_enabled,
            move |all, show| {
                Message::FootprintPocConfigChanged(config.with_show_poc(all).with_show_npoc(show))
            },
        ),
        (!trade_data_enabled).then_some("Enable trade data in pane settings to use."),
        TooltipPosition::Right,
    );
    let mut sections =
        column![inspector::modal_container(visibility)].spacing(inspector::MODAL_SECTION_SPACING);
    if !config.show_poc && !config.show_npoc {
        return sections.into();
    }
    let controls = FootprintPocColorConfig::color_specs()
        .iter()
        .filter_map(|spec| {
            let slot = spec.slot;
            if slot == FootprintPocColorSlot::Poc && !config.show_poc {
                return None;
            }
            let selected = config.colors.color_for(slot);
            let color_choices = theme_color_control(selected, theme_accents, move |accent| {
                Message::FootprintPocConfigChanged(config.with_colors(config.colors.with_color(
                    slot,
                    ThemeColor::with_accent(selected.role, accent, selected.shade),
                )))
            });
            let shade_picklist =
                pick_list(ThemeColorShade::ALL, Some(selected.shade), move |shade| {
                    Message::FootprintPocConfigChanged(config.with_colors(
                        config.colors.with_color(
                            slot,
                            ThemeColor::with_accent(selected.role, selected.accent, shade),
                        ),
                    ))
                })
                .width(Length::Fill);

            let setting = column![color_choices, shade_picklist]
                .width(Length::Fill)
                .spacing(4);

            Some(
                InspectorSection::titled(spec.label, setting)
                    .with_modal_container()
                    .into_element(),
            )
        });

    sections = sections.extend(controls);
    sections.into()
}

fn footprint_imbalance_section(
    config: FootprintImbalanceConfig,
    trade_data_enabled: bool,
    theme_accents: ThemeAccents,
) -> Element<'static, Message> {
    let toggle = checkbox(config.show)
        .label("Imbalance")
        .spacing(8)
        .text_size(crate::style::text_size::SECTION)
        .on_toggle_maybe(trade_data_enabled.then_some(move |show| {
            Message::FootprintImbalanceConfigChanged(config.with_show(show))
        }))
        .width(Length::Fill);
    let toggle = tooltip(
        toggle,
        (!trade_data_enabled).then_some("Enable trade data in pane settings to use."),
        TooltipPosition::Right,
    );

    if !config.show {
        return inspector::modal_container(toggle);
    }

    let threshold = classic_slider_row(
        Some(text("Ask:Bid threshold")),
        100.0..=800.0,
        config.threshold_percent as f32,
        move |threshold_percent| {
            Message::FootprintImbalanceConfigChanged(
                config.with_threshold_percent(threshold_percent.round() as usize),
            )
        },
        |value| format!("{value:.0}%"),
        Some(25.0),
    );
    let imbalance = InspectorSection::new(toggle, threshold).into_element();
    let ignore_zeros = checkbox(config.ignore_zeros)
        .label("Ignore zeros")
        .on_toggle(move |ignore_zeros| {
            Message::FootprintImbalanceConfigChanged(config.with_ignore_zeros(ignore_zeros))
        });
    let color_choices = theme_color_control(config.color, theme_accents, move |accent| {
        Message::FootprintImbalanceConfigChanged(config.with_color(ThemeColor::with_accent(
            config.color.role,
            accent,
            config.color.shade,
        )))
    });
    let shade_picklist =
        pick_list(
            ThemeColorShade::ALL,
            Some(config.color.shade),
            move |shade| {
                Message::FootprintImbalanceConfigChanged(config.with_color(
                    ThemeColor::with_accent(config.color.role, config.color.accent, shade),
                ))
            },
        )
        .width(Length::Fill);

    let marker_color = InspectorSection::titled(
        "Marker color",
        column![color_choices, shade_picklist].spacing(8),
    )
    .into_element();

    inspector::modal_container(
        split_column![
            imbalance,
            ignore_zeros,
            marker_color;
            spacing = inspector::MODAL_SECTION_SPACING
        ]
        .width(Length::Fill),
    )
}

fn footprint_cfg_view(
    footprint: FootprintConfig,
    trade_data_enabled: bool,
    theme_accents: ThemeAccents,
) -> Element<'static, Message> {
    column![
        footprint_section(footprint),
        footprint_imbalance_section(footprint.imbalance, trade_data_enabled, theme_accents),
        footprint_poc_section(footprint.poc, trade_data_enabled, theme_accents),
    ]
    .spacing(inspector::MODAL_SECTION_SPACING)
    .align_x(Alignment::Start)
    .into()
}

fn study_cfg_view(
    modal: StudySettingsState,
    study: KlineStudy,
    basis: data::chart::Basis,
    theme_accents: ThemeAccents,
) -> (inspector::InspectorTab, Element<'static, Message>) {
    let content_for_tab = |tab| {
        study::view(study, basis, theme_accents, tab).map(|content| content.map(Message::Study))
    };

    inspector::tabbed_content(
        modal.tab(),
        Message::StudyTabSelected,
        [
            (
                inspector::InspectorTab::Inputs,
                content_for_tab(inspector::InspectorTab::Inputs),
            ),
            (
                inspector::InspectorTab::Style,
                content_for_tab(inspector::InspectorTab::Style),
            ),
            (
                inspector::InspectorTab::Source,
                content_for_tab(inspector::InspectorTab::Source),
            ),
        ],
    )
}

fn candlestick_color_section<'a>(
    config: CandlestickConfig,
    theme_accents: ThemeAccents,
) -> Element<'a, Message> {
    let colors = config.colors;
    let controls = [
        (CandlestickColorSlot::Bullish, "Bullish"),
        (CandlestickColorSlot::Bearish, "Bearish"),
    ]
    .into_iter()
    .map(|(slot, label)| {
        let selected = colors.color_for(slot);
        let color_choices = theme_color_control(selected, theme_accents, move |accent| {
            Message::CandlestickSettings(CandlestickSettingsMessage::Config(config.with_color(
                slot,
                ThemeColor::with_accent(selected.role, accent, selected.shade),
            )))
        });
        let shade_picklist = pick_list(ThemeColorShade::ALL, Some(selected.shade), move |shade| {
            Message::CandlestickSettings(CandlestickSettingsMessage::Config(config.with_color(
                slot,
                ThemeColor::with_accent(selected.role, selected.accent, shade),
            )))
        })
        .width(Length::Fill);

        let controls = column![color_choices, shade_picklist]
            .width(Length::Fill)
            .spacing(4);

        settings_row(label, controls)
    });

    column(controls).spacing(8).into()
}

fn candlestick_cfg_view<'a>(
    ticker: TickerInfo,
    config: CandlestickConfig,
    mark: MarkKind,
    base_series: Option<SeriesStyleEntry>,
    theme_accents: ThemeAccents,
) -> Element<'a, Message> {
    let opacity = config.opacity_percent.clamp(
        MIN_CANDLESTICK_OPACITY_PERCENT,
        MAX_CANDLESTICK_OPACITY_PERCENT,
    );
    let opacity_section = classic_slider_row(
        Some(text("Opacity")),
        f32::from(MIN_CANDLESTICK_OPACITY_PERCENT)..=f32::from(MAX_CANDLESTICK_OPACITY_PERCENT),
        f32::from(opacity),
        move |value| {
            Message::CandlestickSettings(CandlestickSettingsMessage::Config(
                config.with_opacity_percent(value.round() as u8),
            ))
        },
        |value| format!("{value:.0}%"),
        Some(5.0),
    );

    let selected_mark = mark;
    let mark_controls = row([("Candles", MarkKind::Candle), ("Line", MarkKind::Line)]
        .into_iter()
        .map(|(label, mark)| {
            radio(label, mark, Some(selected_mark), move |value| {
                Message::CandlestickSettings(CandlestickSettingsMessage::Mark(value))
            })
            .into()
        }))
    .spacing(12);

    let ticker_label = crate::widget::text::body(ticker.ticker.symbol_and_exchange_string());
    let display_setting: Element<'a, Message> = if matches!(mark, MarkKind::Candle) {
        column![mark_controls, opacity_section].spacing(8).into()
    } else {
        mark_controls.into()
    };
    let display_section = InspectorSection::titled("Display mark", display_setting)
        .with_modal_container()
        .into_element();

    let content = if matches!(mark, MarkKind::Candle) {
        column![
            ticker_label,
            display_section,
            candlestick_color_section(config, theme_accents),
        ]
        .spacing(inspector::MODAL_SECTION_SPACING)
        .align_x(Alignment::Start)
    } else {
        let mut content =
            column![ticker_label, display_section].spacing(inspector::MODAL_SECTION_SPACING);
        if let Some(series) = base_series {
            content = content.push(
                InspectorSection::titled(
                    "Line style",
                    series.view(theme_accents).map(Message::SeriesEditor),
                )
                .with_modal_container()
                .into_element(),
            );
        }
        content
    };

    content.into()
}

fn series_cfg_view<'a>(
    ticker: TickerInfo,
    series: Option<SeriesStyleEntry>,
    theme_accents: ThemeAccents,
) -> Element<'a, Message> {
    let mut content = column![crate::widget::text::body(
        ticker.ticker.symbol_and_exchange_string()
    ),]
    .spacing(inspector::MODAL_SECTION_SPACING);

    if let Some(series) = series {
        content = content.push(
            InspectorSection::titled(
                "Line",
                series.view(theme_accents).map(Message::SeriesEditor),
            )
            .with_modal_container()
            .into_element(),
        );
    }

    content.into()
}
#[derive(Debug, Clone, PartialEq)]
enum SettingsTarget {
    Main,
    Indicator(IndicatorSettingsState),
    Candlestick,
    Series(TickerInfo),
    Footprint,
    Study(StudySettingsState),
}

impl SettingsTarget {
    fn reset_message(&self, context: &SettingsContext<'_>, scope: ResetScope) -> Option<Message> {
        match self {
            SettingsTarget::Main | SettingsTarget::Footprint => {
                Some(Message::ResetFootprintSettings)
            }
            SettingsTarget::Indicator(modal) => Some(Message::Indicator {
                instance_id: modal.instance_id(),
                message: match scope {
                    ResetScope::Inputs => IndicatorIdSettingsMessage::ResetInputs,
                    ResetScope::Style => IndicatorIdSettingsMessage::ResetStyle,
                    ResetScope::All => return None,
                },
            }),
            SettingsTarget::Candlestick => Some(Message::CandlestickSettings(
                CandlestickSettingsMessage::Reset,
            )),
            SettingsTarget::Series(ticker) => Some(Message::ResetSeriesSettings(*ticker)),
            SettingsTarget::Study(modal) => {
                context.studies.study(modal.study_id())?;
                match scope {
                    ResetScope::Inputs => Some(Message::ResetStudyInputs(modal.study_id())),
                    ResetScope::Style => Some(Message::ResetStudyStyle(modal.study_id())),
                    ResetScope::All => None,
                }
            }
        }
    }

    fn selected_tab(&self) -> inspector::InspectorTab {
        match self {
            SettingsTarget::Indicator(modal) => modal.tab(),
            SettingsTarget::Study(modal) => modal.tab(),
            SettingsTarget::Main
            | SettingsTarget::Candlestick
            | SettingsTarget::Series(_)
            | SettingsTarget::Footprint => inspector::InspectorTab::Inputs,
        }
    }

    fn contextual_title(&self, context: SettingsContext<'_>) -> Option<String> {
        Some(match self {
            SettingsTarget::Main => return None,
            SettingsTarget::Indicator(modal) => modal.indicator().to_string(),
            SettingsTarget::Candlestick => "Base ticker".to_owned(),
            SettingsTarget::Series(_) => "Comparison ticker".to_owned(),
            SettingsTarget::Footprint => "Footprint".to_owned(),
            SettingsTarget::Study(modal) => context
                .studies
                .study(modal.study_id())
                .map_or_else(|| "Study".to_owned(), |study| study.to_string()),
        })
    }

    fn contextual_content<'a>(
        &'a self,
        context: SettingsContext<'a>,
        theme_accents: ThemeAccents,
    ) -> Option<(Option<inspector::InspectorTab>, Element<'a, ChartMessage>)> {
        let presentation = context.presentation();

        let content = match self {
            SettingsTarget::Main => return None,
            SettingsTarget::Indicator(modal) => {
                let (tab, content) = kline_indicator_cfg_view(
                    modal,
                    context
                        .indicators
                        .indicator_data_config(modal.instance_id()),
                    context.indicator_composition_settings(modal.instance_id()),
                    context.basis,
                    presentation.input_coverage.clone(),
                    context
                        .indicators
                        .indicator_style_config(modal.instance_id())
                        .unwrap_or_default(),
                    presentation
                        .presentation(modal.instance_id())
                        .and_then(|presentation| presentation.effective_mark),
                    presentation.style_slots_for(modal.instance_id(), &modal.indicator()),
                    modal
                        .indicator()
                        .mark_specs()
                        .iter()
                        .filter(|spec| {
                            !context
                                .indicators
                                .indicator_mark_selectable(modal.instance_id(), spec.mark)
                        })
                        .map(|spec| spec.mark)
                        .collect(),
                    theme_accents,
                );
                return Some((Some(tab), content.map(ChartMessage::Settings)));
            }
            SettingsTarget::Candlestick => candlestick_cfg_view(
                context.data.base_ticker(),
                context.options.candlestick,
                context
                    .indicators
                    .primary_mark()
                    .unwrap_or(MarkKind::Candle),
                context.series_style_entry(context.data.base_ticker()),
                theme_accents,
            ),
            SettingsTarget::Series(ticker) => {
                series_cfg_view(*ticker, context.series_style_entry(*ticker), theme_accents)
            }
            SettingsTarget::Footprint => footprint_cfg_view(
                context.options.footprint,
                context.trade_data_enabled,
                theme_accents,
            ),
            SettingsTarget::Study(modal) => {
                let study = context.studies.study(modal.study_id())?;
                let (tab, content) = study_cfg_view(*modal, study, context.basis, theme_accents);
                return Some((Some(tab), content.map(ChartMessage::Settings)));
            }
        };

        Some((None, content.map(ChartMessage::Settings)))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResetScope {
    Inputs,
    Style,
    All,
}

impl ResetScope {
    fn label(self) -> &'static str {
        match self {
            Self::Inputs => "Reset inputs",
            Self::Style => "Reset style",
            Self::All => "Reset settings",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(super) struct InspectorState {
    pub(super) data: DataSettingsState,
    target: SettingsTarget,
    reset_confirmation: Option<ResetScope>,
}

impl Default for InspectorState {
    fn default() -> Self {
        Self {
            target: SettingsTarget::Main,
            data: DataSettingsState::default(),
            reset_confirmation: None,
        }
    }
}

impl InspectorState {
    pub(super) fn dismiss_picker(&mut self) -> bool {
        self.data.pickers.dismiss()
    }

    pub(super) fn has_open_picker(&self) -> bool {
        self.data.pickers.has_active_interaction()
    }
    pub(super) fn contextual_title(&self, context: SettingsContext<'_>) -> Option<String> {
        self.target.contextual_title(context)
    }

    pub(super) fn contextual_content<'a>(
        &'a self,
        context: SettingsContext<'a>,
        theme_accents: ThemeAccents,
    ) -> Option<(Option<inspector::InspectorTab>, Element<'a, ChartMessage>)> {
        self.target.contextual_content(context, theme_accents)
    }

    fn cancel_reset_confirmation(&mut self) {
        self.reset_confirmation = None;
    }

    fn confirmed_reset_message(&mut self, context: &SettingsContext<'_>) -> Option<Message> {
        let scope = self.reset_confirmation.take()?;
        self.target.reset_message(context, scope)
    }

    fn set_target(&mut self, target: SettingsTarget) {
        self.target = target;
        self.cancel_reset_confirmation();
    }

    pub(super) fn reconcile_missing_target(&mut self, context: &SettingsContext<'_>) {
        let missing = match &self.target {
            SettingsTarget::Indicator(modal) => context
                .indicators
                .indicator_kind(modal.instance_id())
                .is_none(),
            SettingsTarget::Study(modal) => context.studies.study(modal.study_id()).is_none(),
            SettingsTarget::Series(ticker) => context.series_style_entry(*ticker).is_none(),
            SettingsTarget::Main | SettingsTarget::Candlestick | SettingsTarget::Footprint => false,
        };
        if missing {
            self.target = SettingsTarget::Main;
            self.cancel_reset_confirmation();
        }
    }

    pub(super) fn footer_view<'a>(
        &'a self,
        context: SettingsContext<'a>,
        tab: Option<inspector::InspectorTab>,
    ) -> Option<(f32, Element<'a, ChartMessage>)> {
        if matches!(self.target, SettingsTarget::Main) {
            return None;
        }

        let scope = match tab {
            Some(inspector::InspectorTab::Inputs) => ResetScope::Inputs,
            Some(inspector::InspectorTab::Style) => ResetScope::Style,
            Some(inspector::InspectorTab::Source) => return None,
            None => ResetScope::All,
        };
        self.target.reset_message(&context, scope)?;
        let confirming_reset = self.reset_confirmation == Some(scope);

        let reset: Element<'_, ChartMessage> = if confirming_reset {
            row![
                text(format!("{}?", scope.label()))
                    .size(style::text_size::EMPHASIS)
                    .align_y(Alignment::Center),
                row![
                    button(style::icon_text(style::Icon::Checkmark, 12))
                        .style(|theme, status| style::button::confirm(theme, status, true))
                        .on_press(ChartMessage::Settings(Message::ResetConfirmed)),
                    button(style::icon_text(style::Icon::Close, 12))
                        .style(|theme, status| style::button::cancel(theme, status, true))
                        .on_press(ChartMessage::Settings(Message::ResetCancelled)),
                ]
                .spacing(8)
            ]
            .align_y(Alignment::Center)
            .spacing(24)
            .padding([0, 12])
            .into()
        } else {
            button(text("Reset"))
                .on_press(ChartMessage::Settings(Message::ResetRequested(scope)))
                .into()
        };

        if confirming_reset {
            return Some((
                inspector::InspectorFooter::HEIGHT,
                iced::widget::container(reset)
                    .align_x(Alignment::End)
                    .width(Length::Fill)
                    .padding(0)
                    .style(crate::style::inspector_section)
                    .into(),
            ));
        }
        if tab == Some(inspector::InspectorTab::Inputs)
            && let SettingsTarget::Indicator(modal) = &self.target
        {
            let choices = context.indicator_attachment_choices(modal.instance_id());
            if !choices.is_empty() {
                let instance_id = modal.instance_id();
                let attach = pick_list(choices, None::<IndicatorAttachmentChoice>, move |choice| {
                    ChartMessage::Settings(Message::Indicator {
                        instance_id,
                        message: IndicatorIdSettingsMessage::AddOnSource(choice),
                    })
                })
                .placeholder("Attach an indicator")
                .width(Length::Fill);
                return Some((
                    inspector::InspectorFooter::HEIGHT,
                    row![attach, reset]
                        .align_y(Alignment::Center)
                        .spacing(8)
                        .into(),
                ));
            }
        }

        Some((
            inspector::InspectorFooter::HEIGHT,
            row![space::horizontal(), reset]
                .align_y(Alignment::Center)
                .into(),
        ))
    }

    pub(super) fn update(
        &mut self,
        message: Message,
        context: &SettingsContext<'_>,
    ) -> InspectorEffect {
        if let Message::SeriesEditor(message) = message {
            let ticker = match self.target {
                SettingsTarget::Candlestick => context.data.base_ticker(),
                SettingsTarget::Series(ticker) => ticker,
                _ => return InspectorEffect::None,
            };
            let Some(entry) = context.series_style_entry(ticker) else {
                return InspectorEffect::None;
            };
            return InspectorEffect::Command(match entry.change(message) {
                series_editor::Change::ColorChanged(ticker_info, color) => {
                    ChartCommand::SetSeriesColor { ticker_info, color }
                }
                series_editor::Change::LineWidthChanged(ticker_info, width) => {
                    ChartCommand::SetSeriesLineWidth { ticker_info, width }
                }
                series_editor::Change::StrokeStyleChanged(ticker_info, stroke_style) => {
                    ChartCommand::SetSeriesStrokeStyle {
                        ticker_info,
                        stroke_style,
                    }
                }
            });
        }

        if !matches!(
            &message,
            Message::ResetRequested(_) | Message::ResetConfirmed | Message::ResetCancelled
        ) {
            self.cancel_reset_confirmation();
        }

        match message {
            Message::ResetRequested(scope) => {
                self.reset_confirmation = self.target.reset_message(context, scope).map(|_| scope);
            }
            Message::ResetConfirmed => {
                let Some(message) = self.confirmed_reset_message(context) else {
                    return InspectorEffect::None;
                };
                return self.update(message, context);
            }
            Message::ResetCancelled => self.cancel_reset_confirmation(),
            Message::Indicator {
                instance_id,
                message,
            } => {
                let command = match message {
                    IndicatorIdSettingsMessage::TabSelected(tab) => {
                        if let SettingsTarget::Indicator(modal) = &mut self.target
                            && modal.instance_id() == instance_id
                        {
                            modal.select_tab(tab);
                        }
                        None
                    }
                    IndicatorIdSettingsMessage::OpenExternalUrl(url) => {
                        return InspectorEffect::OpenUrl(url);
                    }
                    IndicatorIdSettingsMessage::InputChanged { id, value, config } => {
                        if let SettingsTarget::Indicator(modal) = &mut self.target
                            && modal.instance_id() == instance_id
                        {
                            modal.set_input_draft(id, value);
                        }
                        config.map(|config| {
                            ChartCommand::indicator_input(IndicatorInputCommand::DataConfig {
                                id: instance_id,
                                config,
                            })
                        })
                    }
                    IndicatorIdSettingsMessage::DataConfig(config) => Some(
                        ChartCommand::indicator_input(IndicatorInputCommand::DataConfig {
                            id: instance_id,
                            config,
                        }),
                    ),
                    IndicatorIdSettingsMessage::AddOnSource(choice) => {
                        Some(ChartCommand::AddIndicatorOnSource {
                            kind: choice.kind,
                            input_id: choice.input_id,
                            source: choice.source,
                        })
                    }
                    IndicatorIdSettingsMessage::SourceSelected {
                        input_id,
                        selection,
                    } => match selection {
                        IndicatorSourceSelection::Declared => Some(ChartCommand::indicator_input(
                            IndicatorInputCommand::BaseSource {
                                id: instance_id,
                                input_id,
                                source: None,
                            },
                        )),
                        IndicatorSourceSelection::Base(source) => Some(
                            ChartCommand::indicator_input(IndicatorInputCommand::BaseSource {
                                id: instance_id,
                                input_id,
                                source: Some(source),
                            }),
                        ),
                        IndicatorSourceSelection::Indicator(source) => Some(
                            ChartCommand::indicator_input(IndicatorInputCommand::SourceBinding {
                                id: instance_id,
                                input_id,
                                source,
                            }),
                        ),
                    },
                    IndicatorIdSettingsMessage::Mark(mark) => context
                        .indicators
                        .indicator_mark_selectable(instance_id, mark)
                        .then_some(ChartCommand::indicator_style(IndicatorStyleCommand::Mark {
                            id: instance_id,
                            mark,
                        })),
                    IndicatorIdSettingsMessage::Color {
                        slot,
                        accent,
                        shade,
                    } => Some(ChartCommand::indicator_style(
                        IndicatorStyleCommand::Color {
                            id: instance_id,
                            slot,
                            accent,
                            shade,
                        },
                    )),
                    IndicatorIdSettingsMessage::FillVisible(visible) => Some(
                        ChartCommand::indicator_style(IndicatorStyleCommand::FillVisibility {
                            id: instance_id,
                            visible,
                        }),
                    ),
                    IndicatorIdSettingsMessage::LineWidth { slot, width } => Some(
                        ChartCommand::indicator_style(IndicatorStyleCommand::LineWidth {
                            id: instance_id,
                            slot,
                            width,
                        }),
                    ),
                    IndicatorIdSettingsMessage::StrokeStyle { slot, stroke_style } => Some(
                        ChartCommand::indicator_style(IndicatorStyleCommand::StrokeStyle {
                            id: instance_id,
                            slot,
                            stroke_style,
                        }),
                    ),
                    IndicatorIdSettingsMessage::ResetInputs => {
                        if let SettingsTarget::Indicator(modal) = &mut self.target
                            && modal.instance_id() == instance_id
                        {
                            modal.clear_input_drafts();
                        }
                        Some(ChartCommand::indicator_input(IndicatorInputCommand::Reset(
                            instance_id,
                        )))
                    }
                    IndicatorIdSettingsMessage::ResetStyle => Some(ChartCommand::indicator_style(
                        IndicatorStyleCommand::Reset(instance_id),
                    )),
                };

                if let Some(command) = command {
                    return InspectorEffect::Command(command);
                }
            }
            Message::StudyTabSelected(tab) => {
                if let SettingsTarget::Study(modal) = &mut self.target {
                    modal.select_tab(tab);
                }
            }
            Message::CandlestickSettings(message) => {
                let command = match message {
                    CandlestickSettingsMessage::Config(config) => {
                        ChartCommand::SetCandlestickConfig { config }
                    }
                    CandlestickSettingsMessage::Mark(mark) => {
                        ChartCommand::SetCandlestickMark { mark }
                    }
                    CandlestickSettingsMessage::Reset => ChartCommand::ResetCandlestickSettings,
                };
                return InspectorEffect::Command(command);
            }
            Message::ClusterKindSelected(kind) => {
                return InspectorEffect::Command(ChartCommand::SetFootprintClusterKind { kind });
            }
            Message::ClusterScalingSelected(scaling) => {
                return InspectorEffect::Command(ChartCommand::SetFootprintClusterScaling {
                    scaling,
                });
            }
            Message::FootprintImbalanceConfigChanged(config) => {
                return InspectorEffect::Command(ChartCommand::SetFootprintImbalanceConfig {
                    config,
                });
            }
            Message::FootprintPocConfigChanged(config) => {
                return InspectorEffect::Command(ChartCommand::SetFootprintPocConfig { config });
            }
            Message::ToggleJumpToDate => {
                self.data.jump_expanded = !self.data.jump_expanded;
                if !self.data.jump_expanded {
                    self.data.pickers.close_panel();
                }
            }
            Message::Picker(field, zone, message) => {
                let data::chart::Basis::Time(timeframe) = context.basis else {
                    return InspectorEffect::None;
                };
                let now = UnixMs::now();
                let current = self.data.field_value(field, timeframe, now);
                let bounds = self.data.field_bounds(field, now);
                let update = self
                    .data
                    .pickers
                    .update(field, message, current, timeframe, zone, bounds);
                if let Some(ts) = update.committed {
                    self.data.set_field_value(field, ts);
                }
                if !update.scroll_to.is_empty() {
                    return InspectorEffect::ScrollWidgets(update.scroll_to);
                }
            }
            Message::TradeDataEnabledChanged(enabled) => {
                return InspectorEffect::Command(ChartCommand::SetTradeDataEnabled(enabled));
            }
            Message::LegendVisibilityChanged(visibility) => {
                return InspectorEffect::Command(ChartCommand::SetLegendVisibility(visibility));
            }
            Message::ResetFootprintSettings => {
                return InspectorEffect::Command(ChartCommand::ResetFootprintSettings);
            }
            Message::ResetSeriesSettings(ticker_info) => {
                return InspectorEffect::Command(ChartCommand::ResetSeriesSettings { ticker_info });
            }
            Message::ResetStudyInputs(id) => {
                return InspectorEffect::Command(ChartCommand::Study(
                    super::StudyCommand::ResetInputs(id),
                ));
            }
            Message::ResetStudyStyle(id) => {
                return InspectorEffect::Command(ChartCommand::Study(
                    super::StudyCommand::ResetStyle(id),
                ));
            }
            Message::Study(message) => {
                let command = match message {
                    study::StudyUpdate::Configure(study) => super::StudyCommand::Configure(study),
                    study::StudyUpdate::SetVolumeProfileSchedule { id, schedule } => {
                        super::StudyCommand::SetVolumeProfileSchedule { id, schedule }
                    }
                };
                return InspectorEffect::Command(ChartCommand::Study(command));
            }
            Message::SeriesEditor(_) => return InspectorEffect::None,
        }

        InspectorEffect::None
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PickerField {
    Jump,
    TradeFrom,
    TradeTo,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct DataSettingsState {
    pickers: crate::widget::date_time_picker::PickerState<PickerField>,
    jump_expanded: bool,
    jump_target: Option<UnixMs>,
    trade_from: Option<UnixMs>,
    trade_to: Option<UnixMs>,
}

impl DataSettingsState {
    const DEFAULT_TRADE_RANGE_M1_BARS: f64 = 120.0;
    const MS_PER_MINUTE: f64 = 60_000.0;

    fn default_trade_range(timeframe: exchange::Timeframe, now: UnixMs) -> (UnixMs, UnixMs) {
        let step_ms = timeframe.to_milliseconds();
        let minutes = (step_ms as f64 / Self::MS_PER_MINUTE).max(1.0);
        let bars = (Self::DEFAULT_TRADE_RANGE_M1_BARS / minutes.sqrt())
            .round()
            .max(1.0) as u64;
        let from = now
            .saturating_sub(step_ms.saturating_mul(bars))
            .floor_to(timeframe);
        (from, now)
    }

    pub(super) fn open_jump(&mut self, center: Option<UnixMs>) {
        self.jump_target = center;
        self.pickers.clear_draft(PickerField::Jump);
        self.jump_expanded = true;
    }

    pub(super) fn on_timeframe_changed(&mut self, timeframe: exchange::Timeframe) {
        self.pickers.close_panel();
        self.pickers.clear_all_drafts();
        if let Some(ts) = self.jump_target.as_mut() {
            *ts = ts.floor_to(timeframe);
        }
        if let Some(ts) = self.trade_from.as_mut() {
            *ts = ts.floor_to(timeframe);
        }
        if let Some(ts) = self.trade_to.as_mut() {
            *ts = ts.floor_to(timeframe);
        }
    }

    pub(super) fn collapse_jump(&mut self) {
        self.jump_expanded = false;
        self.pickers.close_panel();
    }

    pub(super) fn jump_expanded(&self) -> bool {
        self.jump_expanded
    }

    fn field_value(
        &self,
        field: PickerField,
        timeframe: exchange::Timeframe,
        now: UnixMs,
    ) -> Option<UnixMs> {
        let (default_from, default_to) = Self::default_trade_range(timeframe, now);
        match field {
            PickerField::Jump => self.jump_target,
            PickerField::TradeFrom => Some(self.trade_from.unwrap_or(default_from)),
            PickerField::TradeTo => Some(self.trade_to.unwrap_or(default_to)),
        }
    }

    fn set_field_value(&mut self, field: PickerField, value: UnixMs) {
        match field {
            PickerField::Jump => self.jump_target = Some(value),
            PickerField::TradeFrom => self.trade_from = Some(value),
            PickerField::TradeTo => self.trade_to = Some(value),
        }
    }

    fn field_bounds(
        &self,
        field: PickerField,
        now: UnixMs,
    ) -> crate::widget::date_time_picker::PickerBounds {
        crate::widget::date_time_picker::PickerBounds {
            min: None,
            max: now,
            allow_now: field == PickerField::TradeTo,
        }
    }

    pub(super) fn jump_view(
        &self,
        timeframe: exchange::Timeframe,
        zone: data::UserTimezone,
        status: &super::JumpState,
    ) -> Element<'static, ChartMessage> {
        let icon = if self.jump_expanded {
            style::Icon::ChevronDown
        } else {
            style::Icon::ChevronRight
        };
        let header = button(
            row![
                style::icon_text(icon, 10),
                text("Jump to date").size(style::text_size::BODY),
            ]
            .spacing(6)
            .align_y(Alignment::Center)
            .width(Length::Fill),
        )
        .width(Length::Fill)
        .padding([2, 0])
        .style(|theme, status| style::button::transparent(theme, status, false))
        .on_press(ChartMessage::Settings(Message::ToggleJumpToDate));

        let mut content = column![header].spacing(6);

        if self.jump_expanded {
            let now = UnixMs::now();
            let current = self.jump_target;
            let bounds = self.field_bounds(PickerField::Jump, now);
            let picker = self.pickers.view(
                PickerField::Jump,
                current,
                timeframe,
                zone,
                bounds,
                move |msg| ChartMessage::Settings(Message::Picker(PickerField::Jump, zone, msg)),
            );
            let has_draft = self.pickers.has_uncommitted_draft(PickerField::Jump);
            let can_jump = !has_draft && current.is_some_and(|ts| ts <= now);
            let jump_msg = can_jump
                .then_some(current)
                .flatten()
                .map(ChartMessage::JumpToDate);

            content = content.push(picker).push(
                button(text("Jump").align_x(Alignment::Center).width(Length::Fill))
                    .width(Length::Fill)
                    .on_press_maybe(jump_msg),
            );
        }

        match *status {
            super::JumpState::Idle => {}
            super::JumpState::Queued(_) | super::JumpState::Pending(_) => {
                content = content.push(crate::widget::text::muted("Loading candles…"));
            }
            super::JumpState::Failed(error) => {
                content = content.push(text(error).size(style::text_size::SMALL).style(
                    |theme: &iced::Theme| text::Style {
                        color: Some(theme.extended_palette().danger.base.color),
                    },
                ));
            }
        }

        content.into()
    }

    pub(super) fn history_view(
        &self,
        timeframe: exchange::Timeframe,
        zone: data::UserTimezone,
        mode: super::TradeHistoryMode,
        request: &super::ManualHistory,
        active_fetch: Option<crate::connector::fetcher::TradeFetchProgress>,
    ) -> Element<'static, ChartMessage> {
        use super::{ManualHistory, TradeHistoryMode};
        use iced::widget::{radio, space};

        let zone_label = match zone {
            data::UserTimezone::Utc => "UTC",
            data::UserTimezone::Local => "Local",
        };
        let automatic = mode == TradeHistoryMode::Automatic;
        if automatic && let Some(progress) = active_fetch {
            return fetching_trades_view(Some(progress), None, zone, zone_label);
        }
        if !automatic && let ManualHistory::Loading { windows, .. } = request {
            let fallback = windows
                .iter()
                .copied()
                .reduce(|(start, end), (from, to)| (start.min(from), end.max(to)));
            return fetching_trades_view(active_fetch, fallback, zone, zone_label);
        }

        let mut controls = column![
            column![
                radio(
                    "Auto-load visible range",
                    TradeHistoryMode::Automatic,
                    Some(mode),
                    ChartMessage::SetTradeHistory,
                )
                .size(14)
                .spacing(6)
                .text_size(style::text_size::SMALL),
                radio(
                    "Manual",
                    TradeHistoryMode::Manual,
                    Some(mode),
                    ChartMessage::SetTradeHistory,
                )
                .size(14)
                .spacing(6)
                .text_size(style::text_size::SMALL),
            ]
            .spacing(4)
        ]
        .spacing(10);

        if automatic {
            return controls.into();
        }

        if let ManualHistory::Failed(error) = request {
            controls = controls.push(text(*error).size(style::text_size::SMALL).style(
                |theme: &iced::Theme| text::Style {
                    color: Some(theme.extended_palette().danger.base.color),
                },
            ));
        }

        let now = UnixMs::now();
        let (default_from, default_to) = Self::default_trade_range(timeframe, now);
        let trade_from = self.trade_from.unwrap_or(default_from);
        let trade_to = self.trade_to.unwrap_or(default_to);

        let from_picker = self.pickers.view(
            PickerField::TradeFrom,
            Some(trade_from),
            timeframe,
            zone,
            self.field_bounds(PickerField::TradeFrom, now),
            move |msg| ChartMessage::Settings(Message::Picker(PickerField::TradeFrom, zone, msg)),
        );
        let to_picker = self.pickers.view(
            PickerField::TradeTo,
            Some(trade_to),
            timeframe,
            zone,
            self.field_bounds(PickerField::TradeTo, now),
            move |msg| ChartMessage::Settings(Message::Picker(PickerField::TradeTo, zone, msg)),
        );

        let from_row = row![
            field_label("From"),
            space::horizontal(),
            field_label(zone_label),
        ]
        .width(Length::Fill)
        .align_y(Alignment::Center);

        let to_row = crate::tooltip(
            field_label("To"),
            Some("Exclusive end time: candles starting before this time are included"),
            iced::widget::tooltip::Position::Left,
        );

        let has_draft = self.pickers.has_uncommitted_draft(PickerField::TradeFrom)
            || self.pickers.has_uncommitted_draft(PickerField::TradeTo);

        let range_result = if has_draft {
            Err(None)
        } else if trade_from >= trade_to {
            Err(Some("End must be after start."))
        } else if trade_to > now {
            Err(Some("End must be in the past."))
        } else {
            Ok(ChartMessage::LoadTradeDates(trade_from, trade_to))
        };

        let mut fields = column![
            column![from_row, from_picker].spacing(4),
            column![to_row, to_picker].spacing(4),
        ]
        .spacing(6);

        if let Err(Some(error)) = range_result {
            fields = fields.push(text(error).size(style::text_size::SMALL).style(
                |theme: &iced::Theme| text::Style {
                    color: Some(theme.extended_palette().danger.base.color),
                },
            ));
        }

        let load_date_range = button(
            text("Load date range")
                .align_x(Alignment::Center)
                .width(Length::Fill),
        )
        .width(Length::Fill)
        .on_press_maybe(range_result.ok());

        controls
            .push(fields)
            .push(iced::widget::container(load_date_range).padding(iced::padding::top(4)))
            .into()
    }
}

fn field_label(label: &str) -> iced::widget::Text<'_> {
    text(label)
        .size(style::text_size::SMALL)
        .style(|theme: &iced::Theme| text::Style {
            color: Some(
                theme
                    .extended_palette()
                    .background
                    .strong
                    .text
                    .scale_alpha(0.75),
            ),
        })
}

fn fetching_trades_view(
    active: Option<crate::connector::fetcher::TradeFetchProgress>,
    fallback_range: Option<(UnixMs, UnixMs)>,
    zone: data::UserTimezone,
    zone_label: &str,
) -> Element<'static, ChartMessage> {
    let heading = match active {
        Some(progress) => format!("Fetching historical trades ({}%)", progress.pct),
        None => "Fetching historical trades".to_string(),
    };
    let mut info = column![text(heading).size(style::text_size::SMALL)].spacing(4);
    if let Some((from, to)) = active.map(|p| (p.from, p.to)).or(fallback_range) {
        info = info.push(crate::widget::text::muted(format_trade_range(
            from, to, zone, zone_label,
        )));
    }
    let cancel = button(
        text("Cancel")
            .align_x(Alignment::Center)
            .width(Length::Fill),
    )
    .width(Length::Fill)
    .style(button::secondary)
    .on_press(ChartMessage::SetTradeHistory(
        super::TradeHistoryMode::Manual,
    ));

    column![info, cancel].spacing(6).into()
}

fn format_trade_range(
    from: UnixMs,
    to: UnixMs,
    zone: data::UserTimezone,
    zone_label: &str,
) -> String {
    use crate::widget::date_time_picker::{format_date_short, format_hhmm};
    let from_date = format_date_short(from, zone);
    let to_date = format_date_short(to, zone);
    let from_time = format_hhmm(from, zone);
    let to_time = format_hhmm(to, zone);
    if from_date == to_date {
        format!("{from_date}\n{from_time} → {to_time} {zone_label}")
    } else {
        format!("{from_date} {from_time} →\n{to_date} {to_time} {zone_label}")
    }
}
