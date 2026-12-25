use crate::style::{self, Icon, icon_text};
use chrono::{Datelike, LocalResult, NaiveDate, NaiveDateTime, NaiveTime, TimeZone, Timelike};
use data::UserTimezone;
use exchange::{Timeframe, UnixMs};
use iced::{
    Alignment, Element, Length, Theme,
    widget::{button, column, container, opaque, row, rule, scrollable, space, text, text_input},
};

const WEEKDAYS: [&str; 7] = ["Mo", "Tu", "We", "Th", "Fr", "Sa", "Su"];
const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

const FIELD_HEIGHT: f32 = 26.0;
const ROW_HEIGHT: f32 = 22.0;
const ROW_SPACING: f32 = 2.0;
const MAX_VISIBLE_ROWS: usize = 5;
const TIME_INPUT_WIDTH: f32 = 48.0;
const TIME_TOGGLE_WIDTH: f32 = 20.0;
const TWO_COL_POPOVER_WIDTH: f32 = 104.0;
const SINGLE_COL_POPOVER_WIDTH: f32 = 92.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PickerBounds {
    pub min: Option<UnixMs>,
    pub max: UnixMs,
    pub allow_now: bool,
}

impl PickerBounds {
    fn contains(&self, ts: UnixMs) -> bool {
        ts <= self.max && self.min.is_none_or(|min| ts >= min)
    }

    fn date_range(&self, zone: UserTimezone) -> (NaiveDate, NaiveDate) {
        let epoch_date = NaiveDate::from_ymd_opt(1970, 1, 1).expect("unix epoch");
        let min_date = self
            .min
            .and_then(|ts| date_in_zone(ts, zone))
            .map_or(epoch_date, |d| d.max(epoch_date));
        let max_date =
            date_in_zone(self.max, zone).unwrap_or_else(|| zone.local_date(chrono::Utc::now()));
        (min_date, max_date.max(min_date))
    }

    fn anchor_date(&self, current: Option<UnixMs>, zone: UserTimezone) -> NaiveDate {
        date_in_zone(current.unwrap_or(self.max), zone)
            .unwrap_or_else(|| zone.local_date(chrono::Utc::now()))
    }

    fn has_candle_in_dates(
        &self,
        first_date: NaiveDate,
        last_date: NaiveDate,
        timeframe: Timeframe,
        zone: UserTimezone,
    ) -> bool {
        let Some(end_date) = last_date.succ_opt() else {
            return false;
        };
        let (Some(start_ms), Some(end_ms)) = (
            zone.local_midnight_utc_ms(first_date),
            zone.local_midnight_utc_ms(end_date),
        ) else {
            return false;
        };
        if start_ms >= end_ms {
            return false;
        }

        let step = effective_timeframe(timeframe).to_milliseconds().max(1);
        let first_boundary = start_ms.div_ceil(step).saturating_mul(step);
        if first_boundary >= end_ms {
            return false;
        }
        let last_boundary = ((end_ms - 1) / step).saturating_mul(step);

        first_boundary <= self.max.as_u64()
            && self.min.is_none_or(|min| last_boundary >= min.as_u64())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PickerStage {
    CalendarDays { year: i32, month: u32 },
    CalendarMonths { year: i32 },
    CalendarYears { start_year: i32 },
    Time,
    Editing,
}

impl PickerStage {
    fn is_calendar(self) -> bool {
        matches!(
            self,
            Self::CalendarDays { .. } | Self::CalendarMonths { .. } | Self::CalendarYears { .. }
        )
    }

    fn zoom_out(self) -> Self {
        match self {
            Self::CalendarDays { year, .. } => Self::CalendarMonths { year },
            Self::CalendarMonths { year } => {
                let start_year = year - year.rem_euclid(12);
                Self::CalendarYears { start_year }
            }
            other => other,
        }
    }

    fn step_page(self, delta: i32, zone: UserTimezone, bounds: PickerBounds) -> Option<Self> {
        let (min_date, max_date) = bounds.date_range(zone);
        match self {
            Self::CalendarDays { year, month } => {
                let index = month as i32 - 1 + delta;
                let next_year = year + index.div_euclid(12);
                let next_month = index.rem_euclid(12) as u32 + 1;
                let first = NaiveDate::from_ymd_opt(next_year, next_month, 1)?;
                let last = NaiveDate::from_ymd_opt(
                    next_year,
                    next_month,
                    days_in_month(next_year, next_month),
                )?;
                (last >= min_date && first <= max_date).then_some(Self::CalendarDays {
                    year: next_year,
                    month: next_month,
                })
            }
            Self::CalendarMonths { year } => {
                let next_year = year.checked_add(delta)?;
                (next_year >= min_date.year() && next_year <= max_date.year())
                    .then_some(Self::CalendarMonths { year: next_year })
            }
            Self::CalendarYears { start_year } => {
                let next_start = start_year.checked_add(delta * 12)?;
                let next_end = next_start.checked_add(11)?;
                (next_end >= min_date.year() && next_start <= max_date.year()).then_some(
                    Self::CalendarYears {
                        start_year: next_start,
                    },
                )
            }
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum DraftFeedback {
    SnapHint(String),
    Error(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct TimeDraft {
    text: String,
    feedback: Option<DraftFeedback>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Message {
    ToggleDate,
    ToggleTime,
    PrevPage,
    NextPage,
    ZoomOut,
    SelectYear(i32),
    SelectMonth(u32),
    SelectDay(NaiveDate),
    SelectHour(u32),
    SelectTimestamp(UnixMs),
    SelectNow,
    TimeInputChanged(String),
    TimeInputSubmitted,
}

#[derive(Debug, Default)]
pub struct PickerUpdate {
    pub committed: Option<UnixMs>,
    pub scroll_to: Vec<(iced::widget::Id, f32)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PickerState<F: Copy + PartialEq> {
    active: Option<(F, PickerStage)>,
    drafts: Vec<(F, TimeDraft)>,
    hour_scroll_id: iced::widget::Id,
    minute_scroll_id: iced::widget::Id,
}

impl<F: Copy + PartialEq> Default for PickerState<F> {
    fn default() -> Self {
        Self {
            active: None,
            drafts: Vec::new(),
            hour_scroll_id: iced::widget::Id::unique(),
            minute_scroll_id: iced::widget::Id::unique(),
        }
    }
}

impl<F: Copy + PartialEq> PickerState<F> {
    pub fn has_active_interaction(&self) -> bool {
        self.active.is_some() || !self.drafts.is_empty()
    }

    pub fn close_panel(&mut self) {
        self.active = None;
    }

    pub fn dismiss(&mut self) -> bool {
        let had_active = self.active.take().is_some();
        let had_drafts = !self.drafts.is_empty();
        self.drafts.clear();
        had_active || had_drafts
    }

    pub fn clear_draft(&mut self, field: F) {
        if self.active_stage(field) == Some(PickerStage::Editing) {
            self.active = None;
        }
        self.drafts.retain(|(f, _)| *f != field);
    }

    pub fn clear_all_drafts(&mut self) {
        self.drafts.clear();
    }

    pub fn has_uncommitted_draft(&self, field: F) -> bool {
        self.draft(field).is_some()
    }

    fn set_draft(&mut self, field: F, draft: TimeDraft) {
        self.clear_draft(field);
        self.drafts.push((field, draft));
        self.active = Some((field, PickerStage::Editing));
    }

    fn active_stage(&self, field: F) -> Option<PickerStage> {
        self.active
            .as_ref()
            .filter(|(f, _)| *f == field)
            .map(|(_, stage)| *stage)
    }

    fn draft(&self, field: F) -> Option<&TimeDraft> {
        self.drafts
            .iter()
            .find(|(f, _)| *f == field)
            .map(|(_, d)| d)
    }

    pub fn update(
        &mut self,
        field: F,
        msg: Message,
        current: Option<UnixMs>,
        timeframe: Timeframe,
        zone: UserTimezone,
        bounds: PickerBounds,
    ) -> PickerUpdate {
        let timeframe = effective_timeframe(timeframe);
        let mut update = PickerUpdate::default();
        match msg {
            Message::ToggleDate => {
                self.clear_all_drafts();
                if self
                    .active_stage(field)
                    .is_some_and(PickerStage::is_calendar)
                {
                    self.active = None;
                } else {
                    let date = bounds.anchor_date(current, zone);
                    self.active = Some((
                        field,
                        PickerStage::CalendarDays {
                            year: date.year(),
                            month: date.month(),
                        },
                    ));
                }
            }
            Message::ToggleTime => {
                if is_daily(timeframe) {
                    return update;
                }
                self.clear_all_drafts();
                if self.active_stage(field) == Some(PickerStage::Time) {
                    self.active = None;
                } else {
                    self.active = Some((field, PickerStage::Time));
                    let date = bounds.anchor_date(current, zone);
                    let choices = TimeChoices::new(date, timeframe, zone, current);
                    if uses_hour_minute_columns(timeframe) {
                        update
                            .scroll_to
                            .push((self.hour_scroll_id.clone(), choices.hour_offset()));
                    }
                    update.scroll_to.push((
                        self.minute_scroll_id.clone(),
                        choices.offset_for(choices.selected, choices.hour),
                    ));
                }
            }
            Message::PrevPage | Message::NextPage => {
                let delta = if msg == Message::PrevPage { -1 } else { 1 };
                if let Some((f, stage)) = &mut self.active
                    && *f == field
                    && let Some(next) = stage.step_page(delta, zone, bounds)
                {
                    *stage = next;
                }
            }
            Message::ZoomOut => {
                if let Some((f, stage)) = &mut self.active
                    && *f == field
                {
                    *stage = stage.zoom_out();
                }
            }
            Message::SelectYear(year) => {
                if self.active_stage(field).is_some() {
                    self.active = Some((field, PickerStage::CalendarMonths { year }));
                }
            }
            Message::SelectMonth(month) => {
                if let Some(PickerStage::CalendarMonths { year }) = self.active_stage(field) {
                    self.active = Some((field, PickerStage::CalendarDays { year, month }));
                }
            }
            Message::SelectDay(date) => {
                if let Some(ts) = select_date_timestamp(date, current, timeframe, zone, bounds) {
                    self.clear_draft(field);
                    self.active = None;
                    update.committed = Some(ts);
                }
            }
            Message::SelectHour(hour) => {
                let date = bounds.anchor_date(current, zone);
                let choices = TimeChoices::new(date, timeframe, zone, current);
                if let Some(ts) = choices.closest_in_hour(hour, bounds) {
                    self.clear_draft(field);
                    update.committed = Some(ts);
                    update.scroll_to.push((
                        self.minute_scroll_id.clone(),
                        choices.offset_for(Some(ts), Some(hour)),
                    ));
                }
            }
            Message::SelectTimestamp(ts) => {
                if bounds.contains(ts) {
                    self.clear_draft(field);
                    self.active = None;
                    update.committed = Some(ts);
                }
            }
            Message::SelectNow => {
                if bounds.allow_now {
                    self.clear_draft(field);
                    self.active = None;
                    update.committed = Some(bounds.max);
                }
            }
            Message::TimeInputChanged(_) | Message::TimeInputSubmitted => {
                let (text, submit) = if let Message::TimeInputChanged(text) = msg {
                    (text, false)
                } else if let Some(draft) = self.draft(field) {
                    (draft.text.clone(), true)
                } else {
                    return update;
                };
                let date = bounds.anchor_date(current, zone);
                let raw = text.trim();
                let feedback = if !submit && is_incomplete_time(raw) {
                    None
                } else {
                    match parse_local_time(raw, date, zone, bounds) {
                        Ok(ts) => {
                            let snapped = ts.floor_to(timeframe);
                            if !bounds.contains(snapped) {
                                Some(DraftFeedback::Error(
                                    "Time is outside valid bounds.".to_owned(),
                                ))
                            } else if submit || (snapped == ts && raw == text) {
                                self.clear_draft(field);
                                if submit && self.active_stage(field).is_some() {
                                    self.close_panel();
                                }
                                update.committed = Some(snapped);
                                return update;
                            } else {
                                Some(DraftFeedback::SnapHint(format!(
                                    "Press Enter to snap to {}",
                                    format_hhmm(snapped, zone)
                                )))
                            }
                        }
                        Err(err) => Some(DraftFeedback::Error(err.to_owned())),
                    }
                };
                self.set_draft(field, TimeDraft { text, feedback });
            }
        }
        update
    }

    pub fn view<'a, M: Clone + 'a>(
        &self,
        field: F,
        current: Option<UnixMs>,
        timeframe: Timeframe,
        zone: UserTimezone,
        bounds: PickerBounds,
        on_message: impl Fn(Message) -> M + Copy + 'a,
    ) -> Element<'a, M> {
        let timeframe = effective_timeframe(timeframe);
        let active_stage = self.active_stage(field);
        let date_open = active_stage.is_some_and(PickerStage::is_calendar);
        let time_open = active_stage == Some(PickerStage::Time);

        let has_date = current.is_some();
        let date_label = current
            .map(|ts| format_date_short(ts, zone))
            .unwrap_or_else(|| "Select date".to_string());

        let date_btn = button(
            row![
                text(date_label)
                    .size(style::text_size::SMALL)
                    .wrapping(text::Wrapping::None)
                    .width(Length::Fill)
                    .style(move |theme: &Theme| {
                        let palette = theme.extended_palette();
                        text::Style {
                            color: Some(if has_date {
                                palette.background.base.text
                            } else {
                                palette.background.strong.text
                            }),
                        }
                    }),
                icon_text(
                    if date_open {
                        Icon::ChevronUp
                    } else {
                        Icon::ChevronDown
                    },
                    10,
                )
                .style(|theme: &Theme| text::Style {
                    color: Some(theme.extended_palette().background.strong.text),
                }),
            ]
            .spacing(4)
            .height(Length::Fill)
            .align_y(Alignment::Center),
        )
        .width(Length::Fill)
        .height(FIELD_HEIGHT)
        .padding([0, 6])
        .style(move |theme, status| field_button_style(theme, status, date_open))
        .on_press(on_message(Message::ToggleDate));

        let mut compact = row![date_btn].spacing(4).align_y(Alignment::Center);

        if !is_daily(timeframe) {
            let draft = self.draft(field);
            let time_value = draft
                .map(|d| d.text.clone())
                .or_else(|| current.map(|ts| format_hhmm(ts, zone)))
                .unwrap_or_default();
            let feedback = draft.and_then(|d| d.feedback.as_ref());
            let has_error = matches!(feedback, Some(DraftFeedback::Error(_)));
            let has_snap_hint = matches!(feedback, Some(DraftFeedback::SnapHint(_)));

            let time_input = text_input("HH:MM", &time_value)
                .font(style::AZERET_MONO)
                .size(style::text_size::SMALL)
                .padding([0, 2])
                .width(TIME_INPUT_WIDTH)
                .align_x(Alignment::Center)
                .style(transparent_text_input_style)
                .on_input(move |value| on_message(Message::TimeInputChanged(value)))
                .on_submit(on_message(Message::TimeInputSubmitted));

            let time_toggle = button(
                icon_text(
                    if time_open {
                        Icon::ChevronUp
                    } else {
                        Icon::ChevronDown
                    },
                    10,
                )
                .width(Length::Fill)
                .height(Length::Fill)
                .align_x(Alignment::Center)
                .align_y(Alignment::Center)
                .style(|theme: &Theme| text::Style {
                    color: Some(theme.extended_palette().background.strong.text),
                }),
            )
            .width(TIME_TOGGLE_WIDTH)
            .height(FIELD_HEIGHT - 2.0)
            .padding(0)
            .style(|theme, status| style::button::transparent(theme, status, false))
            .on_press(on_message(Message::ToggleTime));

            let time_field = container(
                row![time_input, time_toggle]
                    .align_y(Alignment::Center)
                    .height(Length::Fill),
            )
            .height(FIELD_HEIGHT)
            .padding([0, 2])
            .style(move |theme: &Theme| {
                let palette = theme.extended_palette();
                let (background, border_color) = if has_error {
                    (palette.background.base.color, palette.danger.base.color)
                } else if time_open || has_snap_hint {
                    (palette.background.base.color, palette.primary.base.color)
                } else {
                    (
                        palette.background.weakest.color,
                        palette.background.weak.color,
                    )
                };
                container::Style {
                    background: Some(background.into()),
                    border: iced::Border {
                        width: 1.0,
                        color: border_color,
                        radius: 3.0.into(),
                    },
                    ..Default::default()
                }
            });

            compact = compact.push(time_field);
        }

        let mut col = column![compact].spacing(4);

        if let Some(feedback) = self.draft(field).and_then(|d| d.feedback.as_ref()) {
            let (msg, is_error) = match feedback {
                DraftFeedback::SnapHint(msg) => (msg.clone(), false),
                DraftFeedback::Error(msg) => (msg.clone(), true),
            };
            col = col.push(
                text(msg)
                    .size(style::text_size::SMALL)
                    .style(move |theme: &Theme| {
                        let palette = theme.extended_palette();
                        text::Style {
                            color: Some(if is_error {
                                palette.danger.base.color
                            } else {
                                palette.background.strong.text
                            }),
                        }
                    }),
            );
        }

        if let Some(stage) = active_stage {
            let body = match stage {
                PickerStage::CalendarDays { year, month } => {
                    calendar_days_view(year, month, current, timeframe, zone, bounds, on_message)
                }
                PickerStage::CalendarMonths { year } => {
                    calendar_months_view(year, current, timeframe, zone, bounds, on_message)
                }
                PickerStage::CalendarYears { start_year } => {
                    calendar_years_view(start_year, current, timeframe, zone, bounds, on_message)
                }
                PickerStage::Editing => return col.into(),
                PickerStage::Time => {
                    self.time_picker_view(current, timeframe, zone, bounds, on_message)
                }
            };
            let mut panel = column![body].spacing(4);
            if bounds.allow_now
                && (time_open
                    || (is_daily(timeframe) && matches!(stage, PickerStage::CalendarDays { .. })))
            {
                panel = panel.push(now_button(on_message));
            }
            let panel = container(panel).style(style::modal_container);
            if time_open {
                let width = if uses_hour_minute_columns(timeframe) {
                    TWO_COL_POPOVER_WIDTH
                } else {
                    SINGLE_COL_POPOVER_WIDTH
                };
                col = col.push(row![
                    space::horizontal(),
                    opaque(panel.width(width).padding(4))
                ]);
            } else {
                col = col.push(opaque(panel.width(Length::Fill).padding(8)));
            }
        }

        col.into()
    }

    fn time_picker_view<'a, M: Clone + 'a>(
        &self,
        current: Option<UnixMs>,
        timeframe: Timeframe,
        zone: UserTimezone,
        bounds: PickerBounds,
        on_message: impl Fn(Message) -> M + Copy + 'a,
    ) -> Element<'a, M> {
        let date = bounds.anchor_date(current, zone);
        let choices = TimeChoices::new(date, timeframe, zone, current);
        let split = uses_hour_minute_columns(timeframe);
        let items: Vec<_> = choices
            .times(choices.hour)
            .map(|b| {
                let mut label = if split {
                    format!("{:02}", b.minute)
                } else {
                    format!("{:02}:{:02}", b.hour, b.minute)
                };
                if let Some(offset) = &b.offset_label {
                    label.push(' ');
                    label.push_str(offset);
                }
                list_item_button(
                    label,
                    choices.selected == Some(b.ts),
                    !bounds.contains(b.ts),
                    on_message(Message::SelectTimestamp(b.ts)),
                )
            })
            .collect();
        let height = column_height(items.len().max(choices.hours.len()));
        let times = scrollable_column(self.minute_scroll_id.clone(), items, height);
        if !split {
            return times;
        }
        let hours = choices
            .hours
            .iter()
            .map(|&hour| {
                let enabled = choices.times(Some(hour)).any(|b| bounds.contains(b.ts));
                list_item_button(
                    format!("{hour:02}"),
                    choices.hour == Some(hour),
                    !enabled,
                    on_message(Message::SelectHour(hour)),
                )
            })
            .collect();
        row![
            scrollable_column(self.hour_scroll_id.clone(), hours, height),
            rule::vertical(1.0).style(style::split_ruler),
            times
        ]
        .spacing(2)
        .height(height)
        .into()
    }
}

struct TimeChoices {
    boundaries: Vec<CandleBoundary>,
    hours: Vec<u32>,
    selected: Option<UnixMs>,
    hour: Option<u32>,
}

impl TimeChoices {
    fn new(
        date: NaiveDate,
        timeframe: Timeframe,
        zone: UserTimezone,
        current: Option<UnixMs>,
    ) -> Self {
        let boundaries = day_candle_boundaries(date, timeframe, zone);
        let selected = current.map(|ts| ts.floor_to(timeframe));
        let hours = if uses_hour_minute_columns(timeframe) {
            unique_hours(&boundaries)
        } else {
            Vec::new()
        };
        let hour = boundaries
            .iter()
            .find(|b| Some(b.ts) == selected)
            .map(|b| b.hour)
            .filter(|_| !hours.is_empty())
            .or_else(|| hours.first().copied());
        Self {
            boundaries,
            hours,
            selected,
            hour,
        }
    }

    fn times(&self, hour: Option<u32>) -> impl Iterator<Item = &CandleBoundary> {
        self.boundaries
            .iter()
            .filter(move |b| hour.is_none_or(|h| b.hour == h))
    }

    fn closest_in_hour(&self, hour: u32, bounds: PickerBounds) -> Option<UnixMs> {
        let minute = self
            .boundaries
            .iter()
            .find(|b| Some(b.ts) == self.selected)
            .map_or(0, |b| b.minute);
        self.times(Some(hour))
            .filter(|b| bounds.contains(b.ts))
            .min_by_key(|b| (b.minute.abs_diff(minute), Some(b.ts) != self.selected))
            .map(|b| b.ts)
    }

    fn hour_offset(&self) -> f32 {
        let index = self
            .hours
            .iter()
            .position(|&h| Some(h) == self.hour)
            .unwrap_or(0);
        centered_scroll_offset(index, self.hours.len())
    }

    fn offset_for(&self, selected: Option<UnixMs>, hour: Option<u32>) -> f32 {
        let index = self
            .times(hour)
            .position(|b| Some(b.ts) == selected)
            .unwrap_or(0);
        centered_scroll_offset(index, self.times(hour).count())
    }
}

fn scrollable_column<'a, M: 'a>(
    id: iced::widget::Id,
    items: Vec<Element<'a, M>>,
    height: f32,
) -> Element<'a, M> {
    let col = items.into_iter().fold(
        column![].spacing(ROW_SPACING).width(Length::Fill),
        |c, item| c.push(item),
    );
    scrollable::Scrollable::with_direction(
        col,
        scrollable::Direction::Vertical(
            scrollable::Scrollbar::new()
                .width(3)
                .scroller_width(3)
                .spacing(1),
        ),
    )
    .id(id)
    .height(height)
    .width(Length::Fill)
    .into()
}

fn list_item_button<'a, M: Clone + 'a>(
    label: String,
    is_selected: bool,
    is_disabled: bool,
    msg: M,
) -> Element<'a, M> {
    button(
        text(label)
            .font(style::AZERET_MONO)
            .size(style::text_size::SMALL)
            .align_x(Alignment::Center)
            .align_y(Alignment::Center)
            .width(Length::Fill)
            .height(Length::Fill)
            .wrapping(text::Wrapping::None),
    )
    .width(Length::Fill)
    .height(ROW_HEIGHT)
    .padding([0, 2])
    .style(move |theme, status| cell_style(theme, status, is_selected, false, is_disabled))
    .on_press_maybe((!is_disabled).then_some(msg))
    .into()
}

fn now_button<'a, M: Clone + 'a>(on_message: impl Fn(Message) -> M + Copy + 'a) -> Element<'a, M> {
    button(
        text("Now")
            .size(style::text_size::SMALL)
            .align_x(Alignment::Center)
            .width(Length::Fill),
    )
    .width(Length::Fill)
    .padding([3, 6])
    .style(button::secondary)
    .on_press(on_message(Message::SelectNow))
    .into()
}

fn field_button_style(theme: &Theme, status: button::Status, is_open: bool) -> button::Style {
    let palette = theme.extended_palette();
    let background = if is_open {
        palette.background.base.color
    } else if matches!(status, button::Status::Hovered | button::Status::Pressed) {
        palette.background.weak.color
    } else {
        palette.background.weakest.color
    };
    let border_color = if is_open {
        palette.primary.base.color
    } else if matches!(status, button::Status::Hovered | button::Status::Pressed) {
        palette.background.strong.color
    } else {
        palette.background.weak.color
    };
    button::Style {
        background: Some(background.into()),
        text_color: palette.background.base.text,
        border: iced::Border {
            width: 1.0,
            color: border_color,
            radius: 3.0.into(),
        },
        ..Default::default()
    }
}

fn transparent_text_input_style(theme: &Theme, _status: text_input::Status) -> text_input::Style {
    let palette = theme.extended_palette();
    text_input::Style {
        background: iced::Color::TRANSPARENT.into(),
        border: iced::Border::default(),
        icon: palette.background.strong.text,
        placeholder: palette.background.strong.text,
        value: palette.background.base.text,
        selection: palette.background.strongest.color,
    }
}

fn calendar_days_view<'a, M: Clone + 'a>(
    year: i32,
    month: u32,
    current: Option<UnixMs>,
    timeframe: Timeframe,
    zone: UserTimezone,
    bounds: PickerBounds,
    on_message: impl Fn(Message) -> M + Copy + 'a,
) -> Element<'a, M> {
    let selected_date = current.and_then(|ts| date_in_zone(ts, zone));
    let today = zone.local_date(chrono::Utc::now());
    let stage = PickerStage::CalendarDays { year, month };
    let can_prev = stage.step_page(-1, zone, bounds).is_some();
    let can_next = stage.step_page(1, zone, bounds).is_some();

    let month_name = NaiveDate::from_ymd_opt(year, month, 1)
        .map(|d| d.format("%B %Y").to_string())
        .unwrap_or_default();

    let header = nav_header(month_name, can_prev, can_next, on_message);

    let weekday_row = WEEKDAYS.into_iter().fold(row![].spacing(1), |r, label| {
        r.push(
            text(label)
                .size(10.0)
                .width(Length::Fill)
                .align_x(Alignment::Center)
                .style(|theme: &Theme| text::Style {
                    color: Some(
                        theme
                            .extended_palette()
                            .background
                            .strong
                            .text
                            .scale_alpha(0.6),
                    ),
                }),
        )
    });

    let first_of_month = NaiveDate::from_ymd_opt(year, month, 1).expect("valid year and month");
    let leading_blanks = first_of_month.weekday().num_days_from_monday() as usize;
    let num_days = days_in_month(year, month);

    let mut all_cells: Vec<Element<'a, M>> = Vec::with_capacity(42);
    for _ in 0..leading_blanks {
        all_cells.push(space::horizontal().width(Length::Fill).into());
    }
    for day in 1..=num_days {
        let date = NaiveDate::from_ymd_opt(year, month, day).expect("valid calendar date");
        let is_selected = selected_date == Some(date);
        let is_today = today == date;
        let is_disabled = !bounds.has_candle_in_dates(date, date, timeframe, zone);

        all_cells.push(
            button(
                text(day.to_string())
                    .font(style::AZERET_MONO)
                    .size(style::text_size::SMALL)
                    .align_x(Alignment::Center)
                    .align_y(Alignment::Center)
                    .width(Length::Fill)
                    .height(Length::Fill),
            )
            .width(Length::Fill)
            .height(ROW_HEIGHT)
            .padding(0)
            .style(move |theme, status| {
                cell_style(theme, status, is_selected, is_today, is_disabled)
            })
            .on_press_maybe((!is_disabled).then(|| on_message(Message::SelectDay(date))))
            .into(),
        );
    }

    column![
        header,
        rule::horizontal(1.0).style(style::split_ruler),
        column![weekday_row, grid_from_cells(all_cells, 7, 1, 2)].spacing(4),
    ]
    .spacing(6)
    .into()
}

fn calendar_months_view<'a, M: Clone + 'a>(
    year: i32,
    current: Option<UnixMs>,
    timeframe: Timeframe,
    zone: UserTimezone,
    bounds: PickerBounds,
    on_message: impl Fn(Message) -> M + Copy + 'a,
) -> Element<'a, M> {
    let selected = current.and_then(|ts| date_in_zone(ts, zone));
    let today = zone.local_date(chrono::Utc::now());
    let stage = PickerStage::CalendarMonths { year };
    let can_prev = stage.step_page(-1, zone, bounds).is_some();
    let can_next = stage.step_page(1, zone, bounds).is_some();

    let header = nav_header(year.to_string(), can_prev, can_next, on_message);

    let cells: Vec<Element<'a, M>> = (1u32..=12)
        .map(|month| {
            let first = NaiveDate::from_ymd_opt(year, month, 1).expect("valid month start");
            let last = NaiveDate::from_ymd_opt(year, month, days_in_month(year, month))
                .expect("valid month end");
            let is_disabled = !bounds.has_candle_in_dates(first, last, timeframe, zone);
            let is_selected = selected.is_some_and(|d| d.year() == year && d.month() == month);
            let is_today = today.year() == year && today.month() == month;

            button(
                text(MONTHS[(month - 1) as usize])
                    .size(style::text_size::SMALL)
                    .align_x(Alignment::Center)
                    .width(Length::Fill),
            )
            .width(Length::Fill)
            .padding([5, 2])
            .style(move |theme, status| {
                cell_style(theme, status, is_selected, is_today, is_disabled)
            })
            .on_press_maybe((!is_disabled).then(|| on_message(Message::SelectMonth(month))))
            .into()
        })
        .collect();

    column![
        header,
        rule::horizontal(1.0).style(style::split_ruler),
        grid_from_cells(cells, 3, 2, 2),
    ]
    .spacing(4)
    .into()
}

fn calendar_years_view<'a, M: Clone + 'a>(
    start_year: i32,
    current: Option<UnixMs>,
    timeframe: Timeframe,
    zone: UserTimezone,
    bounds: PickerBounds,
    on_message: impl Fn(Message) -> M + Copy + 'a,
) -> Element<'a, M> {
    let selected_year = current
        .and_then(|ts| date_in_zone(ts, zone))
        .map(|d| d.year());
    let today_year = zone.local_date(chrono::Utc::now()).year();
    let stage = PickerStage::CalendarYears { start_year };
    let can_prev = stage.step_page(-1, zone, bounds).is_some();
    let can_next = stage.step_page(1, zone, bounds).is_some();

    let title = format!("{start_year}-{}", start_year + 11);
    let header = row![
        nav_arrow("‹", can_prev.then(|| on_message(Message::PrevPage))),
        container(
            text(title)
                .size(style::text_size::BODY)
                .align_x(Alignment::Center),
        )
        .center_x(Length::Fill),
        nav_arrow("›", can_next.then(|| on_message(Message::NextPage))),
    ]
    .align_y(Alignment::Center)
    .spacing(2);

    let cells: Vec<Element<'a, M>> = (start_year..start_year + 12)
        .map(|year| {
            let is_disabled = NaiveDate::from_ymd_opt(year, 1, 1)
                .zip(NaiveDate::from_ymd_opt(year, 12, 31))
                .is_none_or(|(first, last)| {
                    !bounds.has_candle_in_dates(first, last, timeframe, zone)
                });
            let is_selected = selected_year == Some(year);
            let is_today = today_year == year;

            button(
                text(year.to_string())
                    .font(style::AZERET_MONO)
                    .size(style::text_size::SMALL)
                    .align_x(Alignment::Center)
                    .width(Length::Fill),
            )
            .width(Length::Fill)
            .padding([5, 2])
            .style(move |theme, status| {
                cell_style(theme, status, is_selected, is_today, is_disabled)
            })
            .on_press_maybe((!is_disabled).then(|| on_message(Message::SelectYear(year))))
            .into()
        })
        .collect();

    column![
        header,
        rule::horizontal(1.0).style(style::split_ruler),
        grid_from_cells(cells, 3, 2, 2),
    ]
    .spacing(4)
    .into()
}

fn nav_header<'a, M: Clone + 'a>(
    title: String,
    can_prev: bool,
    can_next: bool,
    on_message: impl Fn(Message) -> M + Copy + 'a,
) -> Element<'a, M> {
    row![
        nav_arrow("‹", can_prev.then(|| on_message(Message::PrevPage))),
        button(
            text(title)
                .size(style::text_size::BODY)
                .align_x(Alignment::Center)
                .width(Length::Fill),
        )
        .width(Length::Fill)
        .padding([2, 4])
        .style(|theme, status| style::button::transparent(theme, status, false))
        .on_press(on_message(Message::ZoomOut)),
        nav_arrow("›", can_next.then(|| on_message(Message::NextPage))),
    ]
    .align_y(Alignment::Center)
    .spacing(2)
    .into()
}

fn nav_arrow<'a, M: Clone + 'a>(label: &'static str, msg: Option<M>) -> Element<'a, M> {
    let enabled = msg.is_some();
    button(
        text(label)
            .size(style::text_size::BODY)
            .align_x(Alignment::Center)
            .style(move |theme: &Theme| {
                let color = theme.extended_palette().background.strong.text;
                text::Style {
                    color: Some(if enabled {
                        color
                    } else {
                        color.scale_alpha(0.35)
                    }),
                }
            }),
    )
    .padding([1, 6])
    .style(|theme, status| style::button::transparent(theme, status, false))
    .on_press_maybe(msg)
    .into()
}

fn row_from_cells<'a, M: 'a>(cells: Vec<Element<'a, M>>, spacing: u32) -> Element<'a, M> {
    cells
        .into_iter()
        .fold(row![].spacing(spacing).width(Length::Fill), |r, cell| {
            r.push(cell)
        })
        .into()
}

fn grid_from_cells<'a, M: 'a>(
    cells: Vec<Element<'a, M>>,
    cols: usize,
    col_spacing: u32,
    row_spacing: u32,
) -> Element<'a, M> {
    let mut grid = column![].spacing(row_spacing).width(Length::Fill);
    let mut iter = cells.into_iter();
    loop {
        let mut chunk: Vec<Element<'a, M>> = iter.by_ref().take(cols).collect();
        if chunk.is_empty() {
            break;
        }
        while chunk.len() < cols {
            chunk.push(space::horizontal().width(Length::Fill).into());
        }
        grid = grid.push(row_from_cells(chunk, col_spacing));
    }
    grid.into()
}

fn cell_style(
    theme: &Theme,
    status: button::Status,
    is_selected: bool,
    is_today: bool,
    is_disabled: bool,
) -> button::Style {
    let palette = theme.extended_palette();
    if is_disabled {
        return button::Style {
            background: None,
            text_color: palette.background.strong.text.scale_alpha(0.35),
            border: iced::Border::default(),
            ..Default::default()
        };
    }

    if is_selected {
        let bg = if matches!(status, button::Status::Hovered) {
            palette.primary.strong.color
        } else {
            palette.primary.base.color
        };
        return button::Style {
            background: Some(bg.into()),
            text_color: palette.primary.base.text,
            border: iced::Border {
                radius: 3.0.into(),
                ..Default::default()
            },
            ..Default::default()
        };
    }

    let hovered = matches!(status, button::Status::Hovered | button::Status::Pressed);
    button::Style {
        background: hovered.then_some(palette.background.weak.color.into()),
        text_color: if is_today {
            palette.primary.strong.color
        } else {
            palette.background.base.text
        },
        border: iced::Border {
            width: if is_today { 1.0 } else { 0.0 },
            color: palette.primary.base.color.scale_alpha(0.6),
            radius: 3.0.into(),
        },
        ..Default::default()
    }
}

#[derive(Debug, Clone)]
struct CandleBoundary {
    ts: UnixMs,
    hour: u32,
    minute: u32,
    offset_label: Option<String>,
}

fn day_candle_boundaries(
    date: NaiveDate,
    timeframe: Timeframe,
    zone: UserTimezone,
) -> Vec<CandleBoundary> {
    let Some(next_date) = date.succ_opt() else {
        return Vec::new();
    };
    let (Some(start_ms), Some(end_ms)) = (
        zone.local_midnight_utc_ms(date),
        zone.local_midnight_utc_ms(next_date),
    ) else {
        return Vec::new();
    };

    let step = effective_timeframe(timeframe).to_milliseconds().max(1);
    let mut t = UnixMs::new(start_ms.div_ceil(step).saturating_mul(step));
    let mut raw = Vec::new();
    let check_repeats = matches!(zone, UserTimezone::Local);
    let mut counts = [0u8; 1440];

    while t.as_u64() < end_ms {
        if let Some(dt) = t.as_datetime_utc() {
            let local = zone.to_user_datetime(dt);
            let hour = local.hour();
            let minute = local.minute();
            let offset_secs = local.offset().local_minus_utc();
            if check_repeats {
                let idx = (hour * 60 + minute) as usize;
                counts[idx] = counts[idx].saturating_add(1);
            }
            raw.push((t, hour, minute, offset_secs));
        }
        let next = t.saturating_add(step);
        if next <= t {
            break;
        }
        t = next;
    }

    raw.into_iter()
        .map(|(ts, hour, minute, offset_secs)| {
            let offset_label = (check_repeats && counts[(hour * 60 + minute) as usize] > 1)
                .then(|| format_utc_offset_short(offset_secs));
            CandleBoundary {
                ts,
                hour,
                minute,
                offset_label,
            }
        })
        .collect()
}

fn format_utc_offset_short(secs: i32) -> String {
    let sign = if secs >= 0 { '+' } else { '-' };
    let abs = secs.unsigned_abs();
    let h = abs / 3600;
    let m = (abs % 3600) / 60;
    if m == 0 {
        format!("{sign}{h:02}")
    } else {
        format!("{sign}{h:02}:{m:02}")
    }
}

fn unique_hours(boundaries: &[CandleBoundary]) -> Vec<u32> {
    let mut hours = Vec::with_capacity(24);
    for b in boundaries {
        if hours.last() != Some(&b.hour) {
            hours.push(b.hour);
        }
    }
    hours
}

fn column_height(count: usize) -> f32 {
    let rows = count.clamp(1, MAX_VISIBLE_ROWS);
    rows as f32 * ROW_HEIGHT + rows.saturating_sub(1) as f32 * ROW_SPACING
}

fn centered_scroll_offset(selected_index: usize, total: usize) -> f32 {
    if total <= MAX_VISIBLE_ROWS {
        return 0.0;
    }
    let step = ROW_HEIGHT + ROW_SPACING;
    let max_offset = (total - MAX_VISIBLE_ROWS) as f32 * step;
    ((selected_index as f32 - 2.0).max(0.0) * step).min(max_offset)
}

fn select_date_timestamp(
    date: NaiveDate,
    current: Option<UnixMs>,
    timeframe: Timeframe,
    zone: UserTimezone,
    bounds: PickerBounds,
) -> Option<UnixMs> {
    let boundaries = day_candle_boundaries(date, timeframe, zone);
    if boundaries.is_empty() {
        return None;
    }

    if is_daily(timeframe) {
        return boundaries
            .into_iter()
            .find(|b| bounds.contains(b.ts))
            .map(|b| b.ts);
    }

    let desired_hm = current.and_then(|ts| ts.as_datetime_utc()).map(|dt| {
        let local = zone.to_user_datetime(dt);
        (local.hour(), local.minute())
    });

    if let Some((h, m)) = desired_hm {
        let naive = date.and_hms_opt(h, m, 0)?;
        if let Ok(ts) = resolve_local_datetime(naive, zone) {
            let aligned = ts.floor_to(timeframe);
            if date_in_zone(aligned, zone) == Some(date) && bounds.contains(aligned) {
                return Some(aligned);
            }
        }
    }

    let target_mins = desired_hm.map_or(0, |(h, m)| (h * 60 + m) as i64);
    boundaries
        .into_iter()
        .filter(|b| bounds.contains(b.ts))
        .min_by_key(|b| ((b.hour * 60 + b.minute) as i64 - target_mins).abs())
        .map(|b| b.ts)
}

fn parse_local_time(
    input: &str,
    date: NaiveDate,
    zone: UserTimezone,
    bounds: PickerBounds,
) -> Result<UnixMs, &'static str> {
    let (h_str, m_str) = input.split_once(':').ok_or("Use HH:MM format.")?;
    if h_str.is_empty() || m_str.len() != 2 || h_str.len() > 2 {
        return Err("Use HH:MM format.");
    }
    let hour: u32 = h_str.parse().map_err(|_| "Use HH:MM format.")?;
    let minute: u32 = m_str.parse().map_err(|_| "Use HH:MM format.")?;
    let time = NaiveTime::from_hms_opt(hour, minute, 0).ok_or("Invalid time.")?;
    let ndt = date.and_time(time);
    let ts = resolve_local_datetime(ndt, zone)?;

    if ts > bounds.max {
        return Err("Time cannot be in the future.");
    }
    if bounds.min.is_some_and(|min| ts < min) {
        return Err("Time is before minimum bound.");
    }
    Ok(ts)
}

fn resolve_local_datetime(ndt: NaiveDateTime, zone: UserTimezone) -> Result<UnixMs, &'static str> {
    let millis = match zone {
        UserTimezone::Utc => ndt.and_utc().timestamp_millis(),
        UserTimezone::Local => match chrono::Local.from_local_datetime(&ndt) {
            LocalResult::Single(dt) => dt.timestamp_millis(),
            LocalResult::None => return Err("Time does not exist on this date."),
            LocalResult::Ambiguous(_, _) => return Err("Ambiguous local time (DST overlap)."),
        },
    };
    let ms = u64::try_from(millis).map_err(|_| "Date is out of range.")?;
    Ok(UnixMs::new(ms))
}

fn is_incomplete_time(input: &str) -> bool {
    if input.is_empty() {
        return true;
    }
    let chars_ok = input.chars().all(|c| c.is_ascii_digit() || c == ':');
    if !chars_ok || input.len() > 5 {
        return false;
    }
    match input.split_once(':') {
        None => input.len() <= 2,
        Some((h, m)) => {
            h.len() <= 2 && m.len() <= 2 && !m.contains(':') && (h.len() < 2 || m.len() < 2)
        }
    }
}

const MIN_PICKER_STEP_MS: u64 = 60_000;

fn effective_timeframe(timeframe: Timeframe) -> Timeframe {
    if timeframe.to_milliseconds() < MIN_PICKER_STEP_MS {
        Timeframe::M1
    } else {
        timeframe
    }
}

fn is_daily(timeframe: Timeframe) -> bool {
    timeframe == Timeframe::D1
}

fn uses_hour_minute_columns(timeframe: Timeframe) -> bool {
    matches!(
        timeframe,
        Timeframe::M1 | Timeframe::M3 | Timeframe::M5 | Timeframe::M15 | Timeframe::M30
    )
}

fn date_in_zone(ts: UnixMs, zone: UserTimezone) -> Option<NaiveDate> {
    Some(zone.local_date(ts.as_datetime_utc()?))
}

fn days_in_month(year: i32, month: u32) -> u32 {
    let (next_year, next_month) = if month == 12 {
        (year + 1, 1)
    } else {
        (year, month + 1)
    };
    NaiveDate::from_ymd_opt(next_year, next_month, 1)
        .and_then(|d| d.pred_opt())
        .map(|d| d.day())
        .unwrap_or(30)
}

pub fn format_date_short(ts: UnixMs, zone: UserTimezone) -> String {
    ts.as_datetime_utc()
        .map(|dt| zone.to_user_datetime(dt).format("%b %d, %Y").to_string())
        .unwrap_or_default()
}

pub fn format_hhmm(ts: UnixMs, zone: UserTimezone) -> String {
    ts.as_datetime_utc()
        .map(|dt| zone.to_user_datetime(dt).format("%H:%M").to_string())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn leap_day_input_respects_bounds_and_snaps_on_submit() {
        let date = NaiveDate::from_ymd_opt(2024, 2, 29).unwrap();
        assert_eq!(days_in_month(2023, 2), 28);
        assert_eq!(days_in_month(2024, 2), 29);
        let zone = UserTimezone::Utc;
        let midnight = resolve_local_datetime(date.and_hms_opt(0, 0, 0).unwrap(), zone).unwrap();
        let bounds = PickerBounds {
            min: Some(midnight),
            max: midnight.saturating_add(3_600_000),
            allow_now: true,
        };
        let mut picker = PickerState::default();
        for text in ["25:00", "01:01", "00:13"] {
            assert!(
                picker
                    .update(
                        0,
                        Message::TimeInputChanged(text.into()),
                        Some(midnight),
                        Timeframe::M5,
                        zone,
                        bounds
                    )
                    .committed
                    .is_none()
            );
            assert!(picker.has_uncommitted_draft(0));
        }
        assert_eq!(
            picker
                .update(
                    0,
                    Message::TimeInputSubmitted,
                    Some(midnight),
                    Timeframe::M5,
                    zone,
                    bounds
                )
                .committed,
            Some(midnight.saturating_add(600_000))
        );
        assert!(!picker.has_uncommitted_draft(0));
        assert_eq!(day_candle_boundaries(date, Timeframe::H1, zone).len(), 24);
        assert_eq!(date_in_zone(midnight, zone), Some(date));
    }
}
