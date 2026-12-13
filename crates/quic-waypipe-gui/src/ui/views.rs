use std::borrow::Cow;

use iced::alignment::{Horizontal, Vertical};
use iced::widget::{
    button, checkbox, column, container, mouse_area, opaque, pick_list, row, rule, scrollable,
    space, stack, text, text_editor, text_input, tooltip, Id,
};
use iced::{mouse, Alignment, Element, Font, Length};
use quic_waypipe_core::config::APP_NAME;
use quic_waypipe_core::control::{VideoErrorKind, VideoErrorSide};
use quic_waypipe_core::diagnostics::VideoDiagnosticKind;
use rust_i18n::t;

use crate::ui_prefs::{LanguageMode, ThemeMode};

use super::focusable::{focus_gate, focusable};
use super::icons;
use super::modals::view_modal_overlay;
use super::state::{
    cycle_audio_mode, effective_app_default_placeholders, step_audio_mode, AppInstallFilter,
    AudioChoice, ModalState, SplitterKind, ID_APP_AUDIO_BITRATE, ID_APP_COMPRESS,
    ID_APP_LIST_ACTIVE, ID_APP_SCROLL, ID_APP_SEARCH, ID_APP_THREADS, ID_APP_VIDEO,
    ID_DEVICE_LIST_ACTIVE, ID_DEVICE_SCROLL, ID_HEADER_MENU_BTN, ID_LOG_EDITOR,
};
use super::theme::{self, QwpPalette};
use super::{GuiApp, Message};

pub fn make_tooltip<'a>(
    content: impl Into<Element<'a, Message>>,
    tip: impl text::IntoFragment<'a>,
    position: tooltip::Position,
    p: &'static QwpPalette,
) -> Element<'a, Message> {
    tooltip(
        content,
        container(text(tip).size(12))
            .padding([6, 10])
            .style(theme::tooltip_style(p)),
        position,
    )
    .gap(4.0)
    .into()
}

pub fn labeled_row_with_info<'a>(
    label_text: impl text::IntoFragment<'a>,
    info_tip: Option<Cow<'a, str>>,
    control: Element<'a, Message>,
    p: &'static QwpPalette,
) -> Element<'a, Message> {
    let mut label_col = row![text(label_text).size(12).color(p.text_muted)]
        .spacing(4)
        .align_y(Alignment::Center);

    if let Some(tip) = info_tip {
        let icon = container(icons::icon_svg(icons::info_handle(), 14.0, p.info_icon)).padding(2);
        label_col = label_col.push(make_tooltip(icon, tip, tooltip::Position::Top, p));
    }

    let label_box = container(label_col)
        .width(Length::Fixed(170.0))
        .align_y(Vertical::Center);

    row![label_box, container(control).width(Length::Fill)]
        .spacing(10)
        .align_y(Alignment::Center)
        .into()
}

fn view_header_bar<'a>(
    app: &'a GuiApp,
    loc: &'static str,
    p: &'static QwpPalette,
) -> Element<'a, Message> {
    let menu_btn_content = row![
        text(APP_NAME)
            .size(14)
            .font(Font {
                weight: iced::font::Weight::Bold,
                ..Font::DEFAULT
            })
            .color(p.text_header),
        icons::icon_svg(icons::chevron_down_handle(), 12.0, p.text_header),
    ]
    .spacing(6)
    .align_y(Alignment::Center);

    let menu_btn = focusable(
        button(menu_btn_content)
            .padding([4, 10])
            .style(theme::ghost_menu_button_style(p, app.app_menu_open))
            .on_press(Message::ToggleAppMenu),
        Some(Message::ToggleAppMenu),
    )
    .id(Id::new(ID_HEADER_MENU_BTN));

    let menu_with_tip = make_tooltip(
        menu_btn,
        t!("menu.tooltip", locale = loc),
        tooltip::Position::Bottom,
        p,
    );

    let bar = container(
        row![menu_with_tip, space::horizontal()]
            .align_y(Alignment::Center)
            .padding([0, 12]),
    )
    .width(Length::Fill)
    .height(Length::Fixed(44.0))
    .align_y(Vertical::Center)
    .style(theme::header_style(p));

    column![bar, rule::horizontal(1).style(theme::rule_style(p))].into()
}

fn view_left_pane<'a>(
    app: &'a GuiApp,
    loc: &'static str,
    p: &'static QwpPalette,
) -> Element<'a, Message> {
    let add_btn = focusable(
        button(icons::icon_svg(icons::add_handle(), 15.0, iced::Color::WHITE))
            .padding(6)
            .style(theme::primary_button_style(p))
            .on_press(Message::OpenAddDeviceModal),
        Some(Message::OpenAddDeviceModal),
    );

    let header = row![
        text(t!("devices.section", locale = loc))
            .size(12)
            .font(Font {
                weight: iced::font::Weight::Bold,
                ..Font::DEFAULT
            })
            .color(p.text_muted),
        space::horizontal(),
        make_tooltip(
            add_btn,
            t!("devices.tooltip_add", locale = loc),
            tooltip::Position::Bottom,
            p,
        ),
    ]
    .align_y(Alignment::Center)
    .height(Length::Fixed(30.0));

    let devices = app.manager.devices();
    let active_dev_idx = app
        .selected_device_id
        .as_deref()
        .and_then(|id| devices.iter().position(|d| d.id == id))
        .unwrap_or(0);
    let mut list_col = column![].spacing(6);
    for (idx, dev) in devices.iter().enumerate() {
        let is_selected = app.selected_device_id.as_deref() == Some(dev.id.as_str());
        let sub = format!("{}@{}:{}", dev.ssh_user, dev.host, dev.quic_port);

        let text_col = column![
            text(&dev.name)
                .size(13)
                .font(Font {
                    weight: iced::font::Weight::Bold,
                    ..Font::DEFAULT
                })
                .color(p.text_primary)
                .wrapping(text::Wrapping::None),
            text(sub)
                .size(11)
                .color(p.text_muted)
                .wrapping(text::Wrapping::None),
        ]
        .spacing(3)
        .width(Length::Fill)
        .clip(true);

        let mut row_content = row![text_col].spacing(8).align_y(Alignment::Center);

        if is_selected {
            let settings_msg = Message::OpenDeviceSettingsModal(dev.id.clone());
            let gear_btn = focusable(
                button(icons::icon_svg(
                    icons::settings_handle(),
                    14.0,
                    iced::Color::WHITE,
                ))
                .padding(6)
                .style(theme::primary_button_style(p))
                .on_press(settings_msg.clone()),
                Some(settings_msg),
            );

            row_content = row_content.push(make_tooltip(
                gear_btn,
                t!("devices.tooltip_settings", locale = loc),
                tooltip::Position::Top,
                p,
            ));
        }

        let select_msg = Message::SelectDevice(dev.id.clone());
        let item_btn = focusable(
            button(row_content)
                .width(Length::Fill)
                .padding([8, 10])
                .style(theme::list_row_button_style(p, is_selected))
                .on_press(select_msg.clone()),
            Some(select_msg),
        )
        .enabled(idx == active_dev_idx)
        .id_maybe((idx == active_dev_idx).then(|| Id::new(ID_DEVICE_LIST_ACTIVE)))
        .focus_on_click(false)
        .on_arrow_up(Some(Message::SelectPrevDevice))
        .on_arrow_down(Some(Message::SelectNextDevice))
        .border_radius(8.0);

        list_col = list_col.push(item_btn);
    }

    let device_scroll = scrollable(list_col)
        .id(Id::new(ID_DEVICE_SCROLL))
        .height(Length::Fill)
        .width(Length::Fill)
        .style(theme::scrollable_style(p));

    let has_sel = app.selected_device_id.is_some();
    let icon_color = if has_sel {
        p.text_secondary
    } else {
        iced::Color {
            a: p.text_secondary.a * 0.45,
            ..p.text_secondary
        }
    };

    let start_msg = has_sel.then_some(Message::OpenSshActionModal(
        super::state::SshDialogAction::StartServer,
    ));
    let start_btn = focusable(
        button(
            container(icons::icon_svg(icons::play_handle(), 14.0, icon_color))
                .center_x(Length::Fill)
                .center_y(Length::Fill),
        )
        .width(Length::FillPortion(1))
        .height(Length::Fixed(32.0))
        .padding([5, 8])
        .style(theme::secondary_button_style(p))
        .on_press_maybe(start_msg.clone()),
        start_msg,
    );

    let reissue_msg = has_sel.then_some(Message::OpenSshActionModal(
        super::state::SshDialogAction::ReissueCerts,
    ));
    let reissue_btn = focusable(
        button(
            container(icons::icon_svg(icons::cert_handle(), 14.0, icon_color))
                .center_x(Length::Fill)
                .center_y(Length::Fill),
        )
        .width(Length::FillPortion(1))
        .height(Length::Fixed(32.0))
        .padding([5, 8])
        .style(theme::secondary_button_style(p))
        .on_press_maybe(reissue_msg.clone()),
        reissue_msg,
    );

    let bench_enabled = has_sel
        && !app
            .selected_device_id
            .as_deref()
            .is_some_and(|id| app.bench_in_flight_devices.contains(id));
    let bench_icon_color = if bench_enabled {
        p.text_secondary
    } else {
        iced::Color {
            a: p.text_secondary.a * 0.45,
            ..p.text_secondary
        }
    };
    let bench_msg = bench_enabled.then_some(Message::OpenLaunchBenchModal);
    let bench_btn = focusable(
        button(
            container(icons::icon_svg(icons::bench_handle(), 14.0, bench_icon_color))
                .center_x(Length::Fill)
                .center_y(Length::Fill),
        )
        .width(Length::FillPortion(1))
        .height(Length::Fixed(32.0))
        .padding([5, 8])
        .style(theme::secondary_button_style(p))
        .on_press_maybe(bench_msg.clone()),
        bench_msg,
    );

    let remove_msg = has_sel.then_some(Message::OpenSshActionModal(
        super::state::SshDialogAction::RemoveDevice,
    ));
    let remove_btn = focusable(
        button(
            container(icons::icon_svg(icons::trash_handle(), 14.0, icon_color))
                .center_x(Length::Fill)
                .center_y(Length::Fill),
        )
        .width(Length::FillPortion(1))
        .height(Length::Fixed(32.0))
        .padding([5, 8])
        .style(theme::secondary_button_style(p))
        .on_press_maybe(remove_msg.clone()),
        remove_msg,
    );

    let actions = row![
        make_tooltip(
            start_btn,
            t!("devices.tooltip_start_server", locale = loc),
            tooltip::Position::Top,
            p,
        ),
        make_tooltip(
            reissue_btn,
            t!("devices.tooltip_reissue_certs", locale = loc),
            tooltip::Position::Top,
            p,
        ),
        make_tooltip(
            bench_btn,
            t!("devices.tooltip_bench", locale = loc),
            tooltip::Position::Top,
            p,
        ),
        make_tooltip(
            remove_btn,
            t!("devices.tooltip_remove", locale = loc),
            tooltip::Position::Top,
            p,
        ),
    ]
    .spacing(8);

    container(
        column![header, device_scroll, actions]
            .spacing(10)
            .height(Length::Fill),
    )
    .width(Length::Fixed(app.left_width))
    .height(Length::Fill)
    .padding(12)
    .style(theme::pane_style(p))
    .into()
}

fn view_center_pane<'a>(
    app: &'a GuiApp,
    loc: &'static str,
    p: &'static QwpPalette,
) -> Element<'a, Message> {
    let has_dev = app.selected_device_id.is_some();
    let refresh_color = if has_dev {
        p.text_secondary
    } else {
        iced::Color {
            a: p.text_secondary.a * 0.45,
            ..p.text_secondary
        }
    };

    let refresh_msg = has_dev.then_some(Message::RefreshRemoteApps);
    let refresh_btn = focusable(
        button(icons::icon_svg(
            icons::refresh_handle(),
            14.0,
            refresh_color,
        ))
        .padding(6)
        .style(theme::secondary_button_style(p))
        .on_press_maybe(refresh_msg.clone()),
        refresh_msg,
    );

    let header = row![
        text(t!("apps.section", locale = loc))
            .size(12)
            .font(Font {
                weight: iced::font::Weight::Bold,
                ..Font::DEFAULT
            })
            .color(p.text_muted),
        space::horizontal(),
        make_tooltip(
            refresh_btn,
            t!("apps.tooltip_refresh", locale = loc),
            tooltip::Position::Bottom,
            p
        ),
    ]
    .align_y(Alignment::Center)
    .height(Length::Fixed(30.0));

    let search_input = text_input(&t!("apps.search_placeholder", locale = loc), &app.app_search)
        .id(Id::new(ID_APP_SEARCH))
        .on_input(Message::AppSearchChanged)
        .padding([6, 9])
        .size(13)
        .width(Length::Fill)
        .style(theme::text_input_style(p));

    let filter_chk = focusable(
        checkbox(app.installed_only)
            .label(t!("apps.filter_installed_only", locale = loc))
            .text_size(12)
            .size(16)
            .spacing(6)
            .on_toggle(Message::InstalledOnlyToggled)
            .style(theme::checkbox_style(p)),
        Some(Message::InstalledOnlyToggled(!app.installed_only)),
    )
    .border_radius(5.0)
    .ring_outset(3.0);

    let search_row = row![
        search_input,
        make_tooltip(
            filter_chk,
            t!("apps.tooltip_filter", locale = loc),
            tooltip::Position::Top,
            p,
        ),
    ]
    .spacing(8)
    .align_y(Alignment::Center);

    let filter = if app.installed_only {
        AppInstallFilter::InstalledOnly
    } else {
        AppInstallFilter::All
    };

    let mut list_col = column![].spacing(6);
    if let Some(dev) = app.selected_device() {
        let filtered_apps: Vec<_> = dev
            .cached_remote_apps
            .iter()
            .filter_map(|remote_app| {
                let is_installed = dev.installed_apps.contains_key(&remote_app.id);
                super::state::matches_app_filter(remote_app, is_installed, &app.app_search, filter)
                    .then_some((remote_app, is_installed))
            })
            .collect();
        let active_app_idx = app
            .selected_app_id
            .as_deref()
            .and_then(|id| filtered_apps.iter().position(|(a, _)| a.id == id))
            .unwrap_or(0);

        for (idx, (remote_app, is_installed)) in filtered_apps.into_iter().enumerate() {
            let is_selected = app.selected_app_id.as_deref() == Some(remote_app.id.as_str());

            let text_col = column![
                text(&remote_app.name)
                    .size(13)
                    .font(Font {
                        weight: iced::font::Weight::Bold,
                        ..Font::DEFAULT
                    })
                    .color(p.text_primary)
                    .wrapping(text::Wrapping::None),
                text(&remote_app.id)
                    .size(11)
                    .color(p.text_muted)
                    .wrapping(text::Wrapping::None),
            ]
            .spacing(2)
            .width(Length::Fill)
            .clip(true);

            let mut row_content = row![text_col].spacing(8).align_y(Alignment::Center);

            if let Some(diag) = app.active_video_warning(&dev.id, &remote_app.id) {
                let warn_icon = container(icons::icon_svg(
                    icons::warning_handle(),
                    13.0,
                    p.warning_text,
                ))
                .width(Length::Fixed(22.0))
                .height(Length::Fixed(22.0))
                .center_x(Length::Fixed(22.0))
                .center_y(Length::Fixed(22.0))
                .style(theme::badge_warning_style(p));

                let tip_key = match diag.issue {
                    VideoDiagnosticKind::VideoInactive { .. } => "apps.tooltip_video_inactive",
                    VideoDiagnosticKind::VideoError { .. } => "apps.tooltip_video_error",
                };
                row_content = row_content.push(make_tooltip(
                    warn_icon,
                    t!(tip_key, locale = loc),
                    tooltip::Position::Top,
                    p,
                ));
            }

            if is_installed {
                let badge_icon = container(icons::icon_svg(
                    icons::check_handle(),
                    13.0,
                    p.installed_text,
                ))
                .width(Length::Fixed(22.0))
                .height(Length::Fixed(22.0))
                .center_x(Length::Fixed(22.0))
                .center_y(Length::Fixed(22.0))
                .style(theme::badge_installed_style(p));

                row_content = row_content.push(make_tooltip(
                    badge_icon,
                    t!("apps.tooltip_status_installed", locale = loc),
                    tooltip::Position::Top,
                    p,
                ));
            }

            let select_msg = Message::SelectApp(remote_app.id.clone());
            let row_btn = focusable(
                button(row_content)
                    .width(Length::Fill)
                    .padding([8, 10])
                    .style(theme::list_row_button_style(p, is_selected))
                    .on_press(select_msg.clone()),
                Some(select_msg),
            )
            .enabled(idx == active_app_idx)
            .id_maybe((idx == active_app_idx).then(|| Id::new(ID_APP_LIST_ACTIVE)))
            .focus_on_click(false)
            .on_arrow_up(Some(Message::SelectPrevApp))
            .on_arrow_down(Some(Message::SelectNextApp))
            .border_radius(8.0);

            list_col = list_col.push(row_btn);
        }
    }

    let app_scroll = scrollable(list_col)
        .id(Id::new(ID_APP_SCROLL))
        .height(Length::Fill)
        .width(Length::Fill)
        .style(theme::scrollable_style(p));

    container(
        column![header, search_row, app_scroll]
            .spacing(10)
            .height(Length::Fill),
    )
    .width(Length::Fixed(app.center_width))
    .height(Length::Fill)
    .padding(12)
    .style(theme::pane_center_style(p))
    .into()
}

fn view_right_pane<'a>(
    app: &'a GuiApp,
    loc: &'static str,
    p: &'static QwpPalette,
) -> Element<'a, Message> {
    let header = container(
        text(t!("app_info.section", locale = loc))
            .size(12)
            .font(Font {
                weight: iced::font::Weight::Bold,
                ..Font::DEFAULT
            })
            .color(p.text_muted),
    )
    .height(Length::Fixed(30.0))
    .align_y(Vertical::Center);

    let mut content_col = column![header].spacing(12).width(Length::Fill);

    match (app.selected_device(), app.selected_app(), app.app_form.as_ref()) {
        (Some(dev), Some(selected_app), Some(form)) => {
            let is_installed = dev.installed_apps.contains_key(&selected_app.id);
            let active_warning = app.active_video_warning(&dev.id, &selected_app.id);
            let badge_label = if is_installed {
                t!("app_info.badge_installed", locale = loc)
            } else {
                t!("app_info.badge_uninstalled", locale = loc)
            };
            let badge = container(
                text(badge_label)
                    .size(10)
                    .font(Font {
                        weight: iced::font::Weight::Bold,
                        ..Font::DEFAULT
                    }),
            )
            .padding([2, 8])
            .style(move |t| {
                if is_installed {
                    theme::badge_installed_style(p)(t)
                } else {
                    theme::badge_uninstalled_style(p)(t)
                }
            });

            let mut title_row = row![
                text(&selected_app.name)
                    .size(14)
                    .font(Font {
                        weight: iced::font::Weight::Bold,
                        ..Font::DEFAULT
                    })
                    .color(p.text_header)
                    .width(Length::Fill),
            ]
            .spacing(6)
            .align_y(Alignment::Center);

            if let Some(diag) = active_warning {
                let pill_key = match diag.issue {
                    VideoDiagnosticKind::VideoInactive { .. } => "app_info.badge_video_inactive",
                    VideoDiagnosticKind::VideoError { .. } => "app_info.badge_video_error",
                };
                let warn_pill = container(
                    row![
                        icons::icon_svg(icons::warning_handle(), 11.0, p.warning_text),
                        text(t!(pill_key, locale = loc))
                            .size(10)
                            .font(Font {
                                weight: iced::font::Weight::Bold,
                                ..Font::DEFAULT
                            }),
                    ]
                    .spacing(4)
                    .align_y(Alignment::Center),
                )
                .padding([2, 8])
                .style(theme::badge_warning_style(p));
                title_row = title_row.push(warn_pill);
            }
            title_row = title_row.push(badge);

            let exec_cmd = selected_app.command_args.join(" ");
            let exec_display = format!("Exec: {exec_cmd}");
            let copy_msg = Message::CopyToClipboard(exec_cmd);
            let copy_exec_btn = focusable(
                button(icons::icon_svg(icons::copy_handle(), 13.0, p.text_muted))
                    .padding(4)
                    .style(theme::icon_ghost_button_style(p))
                    .on_press(copy_msg.clone()),
                Some(copy_msg),
            )
            .border_radius(6.0);

            let comment: Cow<'_, str> = selected_app
                .comment
                .as_deref()
                .or(selected_app.generic_name.as_deref())
                .map(Cow::Borrowed)
                .unwrap_or_else(|| t!("app_info.no_description", locale = loc));

            let info_card = container(
                column![
                    title_row,
                    text(format!("Desktop ID: {}", selected_app.id))
                        .size(11)
                        .color(p.text_muted),
                    row![
                        text(exec_display)
                            .size(11)
                            .color(p.text_muted)
                            .width(Length::Fill),
                        make_tooltip(
                            copy_exec_btn,
                            t!("actions.tooltip_copy", locale = loc),
                            tooltip::Position::Top,
                            p
                        ),
                    ]
                    .spacing(6)
                    .align_y(Alignment::Center),
                    text(comment).size(11).color(p.text_muted),
                ]
                .spacing(6),
            )
            .width(Length::Fill)
            .padding(12)
            .style(theme::card_style(p));

            let opts_header = container(
                text(t!("app_info.section_launch_options", locale = loc))
                    .size(12)
                    .font(Font {
                        weight: iced::font::Weight::Bold,
                        ..Font::DEFAULT
                    })
                    .color(p.text_muted),
            )
            .height(Length::Fixed(30.0))
            .align_y(Vertical::Center);

            let (ph_compress, ph_video, ph_threads, ph_bitrate) =
                effective_app_default_placeholders(dev);

            let compress_input = text_input(&ph_compress, &form.compress)
                .id(Id::new(ID_APP_COMPRESS))
                .on_input(Message::AppFormCompressChanged)
                .padding([6, 9])
                .size(13)
                .width(Length::Fill)
                .style(theme::text_input_style(p));

            let video_input = text_input(&ph_video, &form.video)
                .id(Id::new(ID_APP_VIDEO))
                .on_input(Message::AppFormVideoChanged)
                .padding([6, 9])
                .size(13)
                .width(Length::Fill)
                .style(theme::text_input_style(p));

            let no_gpu_chk = focusable(
                checkbox(form.no_gpu)
                    .label(t!("device_settings.chk_no_gpu", locale = loc))
                    .text_size(13)
                    .size(16)
                    .spacing(8)
                    .on_toggle(Message::AppFormNoGpuToggled)
                    .style(theme::checkbox_style(p)),
                Some(Message::AppFormNoGpuToggled(!form.no_gpu)),
            )
            .border_radius(5.0)
            .ring_outset(3.0);

            let threads_input = text_input(&ph_threads, &form.threads)
                .id(Id::new(ID_APP_THREADS))
                .on_input(Message::AppFormThreadsChanged)
                .padding([6, 9])
                .size(13)
                .width(Length::Fill)
                .style(theme::text_input_style(p));

            let xwayland_chk = focusable(
                checkbox(form.xwayland)
                    .label(t!("device_settings.chk_xwayland", locale = loc))
                    .text_size(13)
                    .size(16)
                    .spacing(8)
                    .on_toggle(Message::AppFormXwaylandToggled)
                    .style(theme::checkbox_style(p)),
                Some(Message::AppFormXwaylandToggled(!form.xwayland)),
            )
            .border_radius(5.0)
            .ring_outset(3.0);

            let audio_options = AudioChoice::options(loc);
            let audio_selected = Some(AudioChoice::from_mode(form.audio, loc));
            let audio_pick = focusable(
                pick_list(audio_options, audio_selected, |c| {
                    Message::AppFormAudioChanged(c.mode)
                })
                .width(Length::Fill)
                .padding([5, 10])
                .text_size(13)
                .style(theme::pick_list_style(p))
                .menu_style(theme::pick_list_menu_style(p)),
                Some(Message::AppFormAudioChanged(cycle_audio_mode(form.audio))),
            )
            .on_arrow_up(Some(Message::AppFormAudioChanged(step_audio_mode(
                form.audio, true,
            ))))
            .on_arrow_down(Some(Message::AppFormAudioChanged(step_audio_mode(
                form.audio, false,
            ))))
            .border_radius(6.0);

            let audio_mic_chk = focusable(
                checkbox(form.audio_mic)
                    .label(t!("options.chk_audio_mic", locale = loc))
                    .text_size(13)
                    .size(16)
                    .spacing(8)
                    .on_toggle(Message::AppFormAudioMicToggled)
                    .style(theme::checkbox_style(p)),
                Some(Message::AppFormAudioMicToggled(!form.audio_mic)),
            )
            .border_radius(5.0)
            .ring_outset(3.0);

            let bitrate_input = text_input(&ph_bitrate, &form.audio_bitrate_kbps)
                .id(Id::new(ID_APP_AUDIO_BITRATE))
                .on_input(Message::AppFormAudioBitrateChanged)
                .padding([6, 9])
                .size(13)
                .width(Length::Fill)
                .style(theme::text_input_style(p));

            let opts_card = container(
                column![
                    labeled_row_with_info(
                        t!("device_settings.lbl_compress", locale = loc),
                        Some(t!("device_settings.tip_compress", locale = loc)),
                        compress_input.into(),
                        p,
                    ),
                    labeled_row_with_info(
                        t!("device_settings.lbl_video", locale = loc),
                        Some(t!("device_settings.tip_video", locale = loc)),
                        video_input.into(),
                        p,
                    ),
                    labeled_row_with_info(
                        t!("device_settings.lbl_no_gpu", locale = loc),
                        None,
                        no_gpu_chk.into(),
                        p,
                    ),
                    labeled_row_with_info(
                        t!("device_settings.lbl_threads", locale = loc),
                        Some(t!("device_settings.tip_threads", locale = loc)),
                        threads_input.into(),
                        p,
                    ),
                    labeled_row_with_info(
                        t!("device_settings.lbl_xwayland", locale = loc),
                        None,
                        xwayland_chk.into(),
                        p,
                    ),
                    rule::horizontal(1).style(theme::rule_style(p)),
                    labeled_row_with_info(
                        t!("options.lbl_audio", locale = loc),
                        Some(t!("options.tip_audio", locale = loc)),
                        audio_pick.into(),
                        p,
                    ),
                    labeled_row_with_info(
                        t!("options.lbl_audio_mic", locale = loc),
                        None,
                        audio_mic_chk.into(),
                        p,
                    ),
                    labeled_row_with_info(
                        t!("options.lbl_audio_bitrate", locale = loc),
                        Some(t!("options.tip_audio_bitrate", locale = loc)),
                        bitrate_input.into(),
                        p,
                    ),
                ]
                .spacing(8),
            )
            .width(Length::Fill)
            .padding(12)
            .style(theme::card_style(p));

            let primary_label = if is_installed {
                t!("actions.save_app_options", locale = loc)
            } else {
                t!("actions.install", locale = loc)
            };
            let mut action_row = row![
                focusable(
                    button(text(primary_label).size(13))
                        .padding([6, 12])
                        .style(theme::primary_button_style(p))
                        .on_press(Message::InstallOrSaveApp),
                    Some(Message::InstallOrSaveApp),
                ),
            ]
            .spacing(8)
            .align_y(Alignment::Center);

            if is_installed {
                action_row = action_row.push(focusable(
                    button(text(t!("actions.uninstall", locale = loc)).size(13))
                        .padding([6, 12])
                        .style(theme::danger_button_style(p))
                        .on_press(Message::UninstallApp),
                    Some(Message::UninstallApp),
                ));
            }

            action_row = action_row.push(focusable(
                button(text(t!("actions.test_launch", locale = loc)).size(13))
                    .padding([6, 12])
                    .style(theme::secondary_button_style(p))
                    .on_press(Message::TestLaunchApp),
                Some(Message::TestLaunchApp),
            ));

            content_col = content_col.push(info_card);

            if let Some(diag) = active_warning {
                let banner_col = match &diag.issue {
                    VideoDiagnosticKind::VideoInactive { buffer_bytes } => {
                        let mb_str =
                            format!("{:.1}", *buffer_bytes as f64 / (1024.0 * 1024.0));
                        let apply_label = if is_installed {
                            t!("actions.apply_no_gpu_and_save", locale = loc)
                        } else {
                            t!("actions.apply_no_gpu_to_form", locale = loc)
                        };
                        column![
                            row![
                                icons::icon_svg(icons::warning_handle(), 15.0, p.warning_text),
                                text(t!("app_info.video_inactive_title", locale = loc))
                                    .size(12)
                                    .font(Font {
                                        weight: iced::font::Weight::Bold,
                                        ..Font::DEFAULT
                                    })
                                    .color(p.warning_text),
                            ]
                            .spacing(6)
                            .align_y(Alignment::Center),
                            text(t!(
                                "app_info.video_inactive_body",
                                locale = loc,
                                mb = &mb_str
                            ))
                            .size(11)
                            .color(p.text_secondary),
                            row![
                                focusable(
                                    button(text(apply_label).size(12))
                                        .padding([5, 10])
                                        .style(theme::primary_button_style(p))
                                        .on_press(Message::ApplyNoGpuForSelectedApp),
                                    Some(Message::ApplyNoGpuForSelectedApp),
                                ),
                                focusable(
                                    button(
                                        text(t!("actions.dismiss_warning", locale = loc)).size(12)
                                    )
                                    .padding([5, 10])
                                    .style(theme::secondary_button_style(p))
                                    .on_press(Message::DismissVideoWarning),
                                    Some(Message::DismissVideoWarning),
                                ),
                            ]
                            .spacing(8)
                            .align_y(Alignment::Center),
                        ]
                        .spacing(8)
                    }
                    VideoDiagnosticKind::VideoError { side, kind, detail } => {
                        let side_label = match side {
                            VideoErrorSide::Server => t!("app_info.side_server", locale = loc),
                            VideoErrorSide::Client => t!("app_info.side_client", locale = loc),
                        };
                        let (title, body) = match kind {
                            VideoErrorKind::HwUnsupported => (
                                t!("app_info.video_error_hw_unsupported_title", locale = loc),
                                t!(
                                    "app_info.video_error_hw_unsupported_body",
                                    locale = loc,
                                    side = side_label.as_ref()
                                ),
                            ),
                            VideoErrorKind::ImageSizeTooSmall => (
                                t!("app_info.video_error_size_too_small_title", locale = loc),
                                t!(
                                    "app_info.video_error_size_too_small_body",
                                    locale = loc,
                                    side = side_label.as_ref()
                                ),
                            ),
                            VideoErrorKind::FormatNotSupported => (
                                t!(
                                    "app_info.video_error_format_unsupported_title",
                                    locale = loc
                                ),
                                t!(
                                    "app_info.video_error_format_unsupported_body",
                                    locale = loc,
                                    side = side_label.as_ref()
                                ),
                            ),
                            VideoErrorKind::CodecInitFailed | VideoErrorKind::RuntimeFailed => (
                                t!("app_info.video_error_generic_title", locale = loc),
                                t!(
                                    "app_info.video_error_generic_body",
                                    locale = loc,
                                    side = side_label.as_ref()
                                ),
                            ),
                        };
                        column![
                            row![
                                icons::icon_svg(icons::warning_handle(), 15.0, p.warning_text),
                                text(title)
                                    .size(12)
                                    .font(Font {
                                        weight: iced::font::Weight::Bold,
                                        ..Font::DEFAULT
                                    })
                                    .color(p.warning_text),
                            ]
                            .spacing(6)
                            .align_y(Alignment::Center),
                            text(body).size(11).color(p.text_secondary),
                            text(detail.as_str()).size(11).color(p.text_muted),
                            row![focusable(
                                button(text(t!("actions.dismiss_warning", locale = loc)).size(12))
                                    .padding([5, 10])
                                    .style(theme::secondary_button_style(p))
                                    .on_press(Message::DismissVideoWarning),
                                Some(Message::DismissVideoWarning),
                            )]
                            .spacing(8)
                            .align_y(Alignment::Center),
                        ]
                        .spacing(8)
                    }
                };
                let warning_banner = container(banner_col)
                    .width(Length::Fill)
                    .padding(12)
                    .style(theme::warning_banner_style(p));

                content_col = content_col.push(warning_banner);
            }

            content_col = content_col
                .push(opts_header)
                .push(opts_card)
                .push(action_row);
        }
        _ => {
            let empty_card = container(
                text(t!("app_info.empty_selection_hint", locale = loc))
                    .size(12)
                    .color(p.text_muted),
            )
            .width(Length::Fill)
            .padding(12)
            .style(theme::card_style(p));
            content_col = content_col.push(empty_card);
        }
    }

    container(
        scrollable(container(content_col).padding(14))
            .height(Length::Fill)
            .width(Length::Fill)
            .style(theme::scrollable_style(p)),
    )
    .width(Length::Fill)
    .height(Length::Fill)
    .style(theme::pane_style(p))
    .into()
}

fn view_splitter<'a>(
    app: &'a GuiApp,
    kind: SplitterKind,
    p: &'static QwpPalette,
) -> Element<'a, Message> {
    let active = app.dragging_splitter == Some(kind) || app.hovered_splitter == Some(kind);
    let hit = container(rule::vertical(1).style(theme::splitter_rule_style(p, active)))
        .width(Length::Fixed(5.0))
        .height(Length::Fill)
        .center_x(Length::Fixed(5.0));

    mouse_area(hit)
        .on_press(Message::SplitterDragStart(kind))
        .on_enter(Message::SplitterHover(Some(kind)))
        .on_exit(Message::SplitterHover(None))
        .interaction(mouse::Interaction::ResizingHorizontally)
        .into()
}

fn view_footer<'a>(
    app: &'a GuiApp,
    loc: &'static str,
    p: &'static QwpPalette,
) -> Element<'a, Message> {
    let mut col = column![rule::horizontal(1).style(theme::rule_style(p))];

    if app.log_expanded {
        let clear_btn = focusable(
            button(icons::icon_svg(icons::clear_handle(), 13.0, p.text_secondary))
                .padding(5)
                .style(theme::secondary_button_style(p))
                .on_press(Message::ClearLogs),
            Some(Message::ClearLogs),
        );

        let compact_btn = focusable(
            button(icons::icon_svg(
                icons::chevron_down_handle(),
                13.0,
                p.text_secondary,
            ))
            .padding(5)
            .style(theme::secondary_button_style(p))
            .on_press(Message::ToggleLogPanel),
            Some(Message::ToggleLogPanel),
        );

        let toolbar = row![
            text(t!("logs.section", locale = loc))
                .size(12)
                .font(Font {
                    weight: iced::font::Weight::Bold,
                    ..Font::DEFAULT
                })
                .color(p.text_muted),
            make_tooltip(
                clear_btn,
                t!("logs.tooltip_clear", locale = loc),
                tooltip::Position::Top,
                p,
            ),
            space::horizontal(),
            make_tooltip(
                compact_btn,
                t!("logs.tooltip_single_line", locale = loc),
                tooltip::Position::Top,
                p,
            ),
        ]
        .spacing(6)
        .align_y(Alignment::Center);

        let editor = text_editor(&app.log_editor_content)
            .id(Id::new(ID_LOG_EDITOR))
            .height(Length::Fixed(175.0))
            .size(12)
            .padding(6)
            .wrapping(text::Wrapping::WordOrGlyph)
            .on_action(Message::LogEditorAction)
            .style(theme::log_editor_style(p));

        let log_panel = container(column![toolbar, editor].spacing(4))
            .width(Length::Fill)
            .padding(iced::Padding {
                top: 6.0,
                right: 12.0,
                bottom: 8.0,
                left: 12.0,
            })
            .style(theme::log_panel_style(p));

        col = col
            .push(log_panel)
            .push(rule::horizontal(1).style(theme::rule_style(p)));
    }

    let dot = container(space::Space::new())
        .width(Length::Fixed(8.0))
        .height(Length::Fixed(8.0))
        .style(theme::status_dot_style(p, app.status_is_error));

    let status_lbl = text(&app.status_text)
        .size(12)
        .font(Font {
            weight: if app.status_is_error {
                iced::font::Weight::Bold
            } else {
                iced::font::Weight::Normal
            },
            ..Font::DEFAULT
        })
        .color(if app.status_is_error {
            p.status_text_error
        } else {
            p.status_text
        })
        .wrapping(text::Wrapping::None)
        .width(Length::Fill);

    let mut status_row = row![dot, container(status_lbl).width(Length::Fill).clip(true)]
        .spacing(8)
        .align_y(Alignment::Center);

    if !app.log_expanded {
        let toggle_btn = focusable(
            button(icons::icon_svg(
                icons::chevron_up_handle(),
                13.0,
                p.text_secondary,
            ))
            .padding(5)
            .style(theme::secondary_button_style(p))
            .on_press(Message::ToggleLogPanel),
            Some(Message::ToggleLogPanel),
        );
        status_row = status_row.push(make_tooltip(
            toggle_btn,
            t!("logs.tooltip_toggle", locale = loc),
            tooltip::Position::Top,
            p,
        ));
    }

    let status_bar = container(status_row)
        .width(Length::Fill)
        .height(Length::Fixed(34.0))
        .padding([4, 12])
        .align_y(Vertical::Center)
        .style(theme::footer_style(p));

    col.push(status_bar).into()
}

fn menu_radio_item<'a>(
    label: impl text::IntoFragment<'a>,
    active: bool,
    msg: Message,
    p: &'static QwpPalette,
) -> Element<'a, Message> {
    let indicator: Element<'a, Message> = if active {
        container(icons::icon_svg(icons::check_handle(), 13.0, p.primary))
            .width(Length::Fixed(16.0))
            .center_x(Length::Fixed(16.0))
            .into()
    } else {
        container(space::Space::new())
            .width(Length::Fixed(16.0))
            .into()
    };

    focusable(
        button(
            row![indicator, text(label).size(13)]
                .spacing(8)
                .align_y(Alignment::Center),
        )
        .width(Length::Fill)
        .padding([6, 10])
        .style(theme::menu_item_button_style(p, active))
        .on_press(msg.clone()),
        Some(msg),
    )
    .on_arrow_up(Some(Message::TabPressed { shift: true }))
    .on_arrow_down(Some(Message::TabPressed { shift: false }))
    .border_radius(6.0)
    .into()
}

fn view_app_menu_overlay<'a>(
    app: &'a GuiApp,
    loc: &'static str,
    p: &'static QwpPalette,
) -> Element<'a, Message> {
    let menu_card = container(
        column![
            text(t!("menu.style", locale = loc))
                .size(11)
                .font(Font {
                    weight: iced::font::Weight::Bold,
                    ..Font::DEFAULT
                })
                .color(p.text_muted),
            menu_radio_item(
                t!("menu.style_light", locale = loc),
                app.prefs.theme == ThemeMode::Light,
                Message::SetTheme(ThemeMode::Light),
                p,
            ),
            menu_radio_item(
                t!("menu.style_dark", locale = loc),
                app.prefs.theme == ThemeMode::Dark,
                Message::SetTheme(ThemeMode::Dark),
                p,
            ),
            menu_radio_item(
                t!("menu.style_system", locale = loc),
                app.prefs.theme == ThemeMode::System,
                Message::SetTheme(ThemeMode::System),
                p,
            ),
            rule::horizontal(1).style(theme::rule_style(p)),
            text(t!("menu.language", locale = loc))
                .size(11)
                .font(Font {
                    weight: iced::font::Weight::Bold,
                    ..Font::DEFAULT
                })
                .color(p.text_muted),
            menu_radio_item(
                t!("menu.language_ja", locale = loc),
                app.prefs.language == LanguageMode::Ja,
                Message::SetLanguage(LanguageMode::Ja),
                p,
            ),
            menu_radio_item(
                t!("menu.language_en", locale = loc),
                app.prefs.language == LanguageMode::En,
                Message::SetLanguage(LanguageMode::En),
                p,
            ),
            menu_radio_item(
                t!("menu.language_system", locale = loc),
                app.prefs.language == LanguageMode::System,
                Message::SetLanguage(LanguageMode::System),
                p,
            ),
            rule::horizontal(1).style(theme::rule_style(p)),
            focusable(
                button(text(t!("menu.about", locale = loc)).size(13))
                    .width(Length::Fill)
                    .padding([6, 10])
                    .style(theme::menu_item_button_style(p, false))
                    .on_press(Message::OpenAboutModal),
                Some(Message::OpenAboutModal),
            )
            .on_arrow_up(Some(Message::TabPressed { shift: true }))
            .on_arrow_down(Some(Message::TabPressed { shift: false }))
            .border_radius(6.0),
        ]
        .spacing(4),
    )
    .width(Length::Fixed(230.0))
    .padding(8)
    .style(theme::popover_card_style(p));

    let anchored = container(opaque(menu_card))
        .padding(iced::Padding {
            top: 46.0,
            left: 12.0,
            right: 0.0,
            bottom: 0.0,
        })
        .align_x(Horizontal::Left)
        .align_y(Vertical::Top);

    let dismiss_backdrop = mouse_area(
        container(space::Space::new())
            .width(Length::Fill)
            .height(Length::Fill),
    )
    .on_press(Message::CloseAppMenu);

    stack![dismiss_backdrop, anchored].into()
}

pub fn view_root<'a>(app: &'a GuiApp) -> Element<'a, Message> {
    let loc = app.locale();
    let p = app.palette();

    let body = row![
        view_left_pane(app, loc, p),
        view_splitter(app, SplitterKind::Left, p),
        view_center_pane(app, loc, p),
        view_splitter(app, SplitterKind::Center, p),
        view_right_pane(app, loc, p),
    ]
    .height(Length::Fill)
    .width(Length::Fill);

    let main_layout = container(
        column![view_header_bar(app, loc, p), body, view_footer(app, loc, p)]
            .width(Length::Fill)
            .height(Length::Fill),
    )
    .width(Length::Fill)
    .height(Length::Fill);

    let overlay_active = app.app_menu_open || !matches!(app.modal, ModalState::None);
    let mut layers: Vec<Element<'a, Message>> =
        vec![focus_gate(main_layout, overlay_active).into()];

    if app.app_menu_open {
        layers.push(view_app_menu_overlay(app, loc, p));
    }

    if let Some(modal_overlay) = view_modal_overlay(app, loc, p) {
        layers.push(modal_overlay);
    }

    stack(layers)
        .width(Length::Fill)
        .height(Length::Fill)
        .into()
}
