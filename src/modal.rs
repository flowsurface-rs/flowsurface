pub mod audio;
pub mod layout_manager;
pub mod network_editor;
pub mod pane;
pub mod settings;
pub mod theme_editor;

use iced::widget::{container, mouse_area, opaque};
use iced::{Alignment, Element, Length, mouse, padding};
pub use layout_manager::LayoutManager;
pub use pane::stream::{self, ModifierKind};
pub use theme_editor::ThemeEditor;

pub fn dashboard_modal<'a, Message>(
    content: impl Into<Element<'a, Message>>,
    on_blur: Message,
    padding: padding::Padding,
    align_y: Alignment,
    align_x: Alignment,
) -> Element<'a, Message>
where
    Message: Clone + 'a,
{
    mouse_area(
        container(opaque(content))
            .width(Length::Fill)
            .height(Length::Fill)
            .padding(padding)
            .align_y(align_y)
            .align_x(align_x),
    )
    .on_press(on_blur)
    .interaction(mouse::Interaction::Idle)
    .into()
}

pub fn link_group_modal<'a, Message>(
    selected_group: Option<data::layout::pane::LinkGroup>,
    settings: data::layout::dashboard::LinkSettings,
    on_switch: impl Fn(Option<data::layout::pane::LinkGroup>) -> Message + Copy + 'a,
    on_settings: impl Fn(data::layout::dashboard::LinkSettings) -> Message + Copy + 'a,
) -> Element<'a, Message>
where
    Message: Clone + 'a,
{
    use crate::style;
    use crate::widget::button_with_tooltip;
    use data::layout::{dashboard::LinkSettings, pane::LinkGroup};
    use iced::widget::{button, checkbox, column, row, rule, text, tooltip};

    let mut grid = column![].spacing(4);

    for row_groups in LinkGroup::ALL.chunks(3) {
        let mut button_row = row![].spacing(4);

        for &group in row_groups {
            let is_selected = selected_group == Some(group);
            let btn_content = text(group.to_string()).font(style::AZERET_MONO);

            let btn = if is_selected {
                button_with_tooltip(
                    btn_content.align_x(Alignment::Center),
                    on_switch(None),
                    Some("Unlink"),
                    tooltip::Position::Bottom,
                    move |theme, status| style::button::menu_body(theme, status, true),
                )
            } else {
                button(btn_content.align_x(Alignment::Center))
                    .on_press(on_switch(Some(group)))
                    .style(move |theme, status| style::button::menu_body(theme, status, false))
                    .into()
            };

            button_row = button_row.push(btn);
        }

        grid = grid.push(button_row);
    }

    let header = |label| {
        text(label)
            .size(style::text_size::SMALL)
            .style(style::secondary_text)
    };

    let group_col = column![header("Link group"), grid].spacing(8);

    let content: Element<'a, Message> = if selected_group.is_some() {
        let checkboxes = column![
            checkbox(settings.ticker)
                .label("Ticker")
                .on_toggle(move |ticker| on_settings(LinkSettings { ticker, ..settings })),
            checkbox(settings.basis)
                .label("Interval")
                .on_toggle(move |basis| on_settings(LinkSettings { basis, ..settings })),
            checkbox(settings.crosshair)
                .label("Crosshair")
                .on_toggle(move |crosshair| {
                    on_settings(LinkSettings {
                        crosshair,
                        ..settings
                    })
                }),
            checkbox(settings.settings)
                .label("Settings")
                .on_toggle(move |value| {
                    on_settings(LinkSettings {
                        settings: value,
                        ..settings
                    })
                }),
        ]
        .spacing(6);

        let sync_col = column![header("Sync"), checkboxes].spacing(8);

        row![
            group_col,
            rule::vertical(1.0).style(style::split_ruler),
            sync_col
        ]
        .spacing(12)
        .height(Length::Shrink)
        .into()
    } else {
        group_col.into()
    };

    container(content)
        .padding(12)
        .style(style::chart_modal)
        .into()
}
