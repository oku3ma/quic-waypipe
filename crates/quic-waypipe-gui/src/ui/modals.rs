use iced::alignment::{Horizontal, Vertical};
use iced::widget::{
    button, checkbox, column, container, mouse_area, opaque, pick_list, row, rule, scrollable,
    space, stack, text, text_input, tooltip, Id,
};
use iced::{Alignment, Element, Font, Length};
use quic_waypipe_core::config::APP_NAME;
use rust_i18n::t;

use super::focusable::focusable;
use super::icons;
use super::state::{
    cycle_audio_mode, cycle_bench_buffer_mode, cycle_bench_load_pattern, cycle_bench_pacing_mode,
    cycle_bench_resolution, cycle_profile_preset, profile_default_placeholders, step_audio_mode,
    step_bench_buffer_mode, step_bench_load_pattern, step_bench_pacing_mode,
    step_bench_resolution, step_profile_preset, AddDeviceForm, AudioChoice, BenchBufferModeChoice,
    BenchLaunchForm, BenchLoadPatternChoice, BenchPacingModeChoice, BenchResolutionChoice,
    ConfirmRestartServerState, DeviceSettingsForm, ModalState, ProfileChoice, RestartConfirmAction,
    SshActionForm, SshDialogAction, ID_ABOUT_CLOSE_BTN, ID_ADD_DEV_HOST, ID_ADD_DEV_NAME,
    ID_ADD_DEV_QUIC_PORT, ID_ADD_DEV_REMOTE_BIN, ID_ADD_DEV_SSH_PASSWORD, ID_ADD_DEV_SSH_PORT,
    ID_ADD_DEV_SSH_USER, ID_BENCH_COMPRESS, ID_BENCH_DURATION, ID_BENCH_FPS, ID_BENCH_THREADS,
    ID_BENCH_VIDEO, ID_DEV_SET_AUDIO_BITRATE, ID_DEV_SET_BULK, ID_DEV_SET_COMPRESS,
    ID_DEV_SET_REMOTE_BIN, ID_DEV_SET_THREADS, ID_DEV_SET_VIDEO, ID_SSH_ACTION_PASSWORD,
};
use super::theme::{self, QwpPalette};
use super::views::{labeled_row_with_info, make_tooltip};
use super::{GuiApp, Message};

fn modal_shell<'a>(
    title: String,
    width: f32,
    error: Option<&'a str>,
    body: Element<'a, Message>,
    footer_buttons: Element<'a, Message>,
    p: &'static QwpPalette,
) -> Element<'a, Message> {
    let header = container(
        row![
            text(title)
                .size(14)
                .font(Font {
                    weight: iced::font::Weight::Bold,
                    ..Font::DEFAULT
                })
                .color(p.text_header)
                .width(Length::Fill),
            focusable(
                button(icons::icon_svg(icons::close_handle(), 14.0, p.text_muted))
                    .padding(5)
                    .style(theme::icon_ghost_button_style(p))
                    .on_press(Message::CloseModal),
                Some(Message::CloseModal),
            )
            .border_radius(6.0),
        ]
        .spacing(8)
        .align_y(Alignment::Center),
    )
    .padding([10, 14])
    .style(theme::header_style(p));

    let mut content_col = column![].spacing(10);
    if let Some(err_msg) = error {
        content_col = content_col.push(
            container(text(err_msg).size(12).color(p.danger_text))
                .width(Length::Fill)
                .padding([8, 12])
                .style(theme::error_banner_style(p)),
        );
    }
    content_col = content_col.push(body).push(footer_buttons);

    let card = container(column![
        header,
        rule::horizontal(1).style(theme::rule_style(p)),
        container(
            scrollable(container(content_col).padding(14))
                .style(theme::scrollable_style(p)),
        )
        .max_height(620.0),
    ])
    .width(Length::Fixed(width))
    .style(theme::modal_card_style(p));

    let backdrop = mouse_area(
        container(space::Space::new())
            .width(Length::Fill)
            .height(Length::Fill)
            .style(theme::modal_backdrop_style(p)),
    )
    .on_press(Message::CloseModal);

    let centered = container(opaque(card))
        .width(Length::Fill)
        .height(Length::Fill)
        .center_x(Length::Fill)
        .center_y(Length::Fill)
        .padding(20);

    stack![backdrop, centered].into()
}

fn desc_card<'a>(
    desc: impl text::IntoFragment<'a>,
    p: &'static QwpPalette,
) -> Element<'a, Message> {
    container(text(desc).size(13).color(p.text_secondary))
        .width(Length::Fill)
        .padding([14, 16])
        .style(theme::card_style(p))
        .into()
}

fn copyable_target_row<'a>(
    label: impl text::IntoFragment<'a>,
    target: &'a str,
    loc: &'static str,
    p: &'static QwpPalette,
) -> Element<'a, Message> {
    let copy_msg = Message::CopyToClipboard(target.to_string());
    let copy_btn = focusable(
        button(icons::icon_svg(icons::copy_handle(), 13.0, p.text_muted))
            .padding(4)
            .style(theme::icon_ghost_button_style(p))
            .on_press(copy_msg.clone()),
        Some(copy_msg),
    )
    .border_radius(6.0);

    let value_row = row![
        text(target)
            .size(13)
            .color(p.text_primary)
            .width(Length::Fill),
        make_tooltip(
            copy_btn,
            t!("actions.tooltip_copy", locale = loc),
            tooltip::Position::Top,
            p,
        ),
    ]
    .spacing(6)
    .align_y(Alignment::Center);

    labeled_row_with_info(label, None, value_row.into(), p)
}

fn view_add_device_modal<'a>(
    form: &'a AddDeviceForm,
    loc: &'static str,
    p: &'static QwpPalette,
) -> Element<'a, Message> {
    let body = column![
        desc_card(t!("add_device.desc", locale = loc), p),
        labeled_row_with_info(
            t!("add_device.lbl_name", locale = loc),
            None,
            text_input(&t!("add_device.ph_name", locale = loc), &form.name)
                .id(Id::new(ID_ADD_DEV_NAME))
                .on_input(Message::AddDeviceNameChanged)
                .padding([6, 9])
                .size(13)
                .width(Length::Fill)
                .style(theme::text_input_style(p))
                .into(),
            p,
        ),
        labeled_row_with_info(
            t!("add_device.lbl_host", locale = loc),
            None,
            text_input(&t!("add_device.ph_host", locale = loc), &form.host)
                .id(Id::new(ID_ADD_DEV_HOST))
                .on_input(Message::AddDeviceHostChanged)
                .padding([6, 9])
                .size(13)
                .width(Length::Fill)
                .style(theme::text_input_style(p))
                .into(),
            p,
        ),
        labeled_row_with_info(
            t!("add_device.lbl_quic_port", locale = loc),
            None,
            text_input("4433", &form.quic_port)
                .id(Id::new(ID_ADD_DEV_QUIC_PORT))
                .on_input(Message::AddDeviceQuicPortChanged)
                .padding([6, 9])
                .size(13)
                .width(Length::Fill)
                .style(theme::text_input_style(p))
                .into(),
            p,
        ),
        labeled_row_with_info(
            t!("add_device.lbl_ssh_user", locale = loc),
            None,
            text_input(&t!("add_device.ph_ssh_user", locale = loc), &form.ssh_user)
                .id(Id::new(ID_ADD_DEV_SSH_USER))
                .on_input(Message::AddDeviceSshUserChanged)
                .padding([6, 9])
                .size(13)
                .width(Length::Fill)
                .style(theme::text_input_style(p))
                .into(),
            p,
        ),
        labeled_row_with_info(
            t!("add_device.lbl_ssh_port", locale = loc),
            None,
            text_input("22", &form.ssh_port)
                .id(Id::new(ID_ADD_DEV_SSH_PORT))
                .on_input(Message::AddDeviceSshPortChanged)
                .padding([6, 9])
                .size(13)
                .width(Length::Fill)
                .style(theme::text_input_style(p))
                .into(),
            p,
        ),
        labeled_row_with_info(
            t!("add_device.lbl_ssh_password", locale = loc),
            Some(t!("add_device.tip_ssh_password", locale = loc)),
            text_input("", &form.ssh_password)
                .id(Id::new(ID_ADD_DEV_SSH_PASSWORD))
                .secure(true)
                .on_input(Message::AddDeviceSshPasswordChanged)
                .padding([6, 9])
                .size(13)
                .width(Length::Fill)
                .style(theme::text_input_style(p))
                .into(),
            p,
        ),
        labeled_row_with_info(
            t!("add_device.lbl_remote_bin", locale = loc),
            Some(t!("add_device.tip_remote_bin", locale = loc)),
            text_input("quic-waypipe-server", &form.remote_bin)
                .id(Id::new(ID_ADD_DEV_REMOTE_BIN))
                .on_input(Message::AddDeviceRemoteBinChanged)
                .padding([6, 9])
                .size(13)
                .width(Length::Fill)
                .style(theme::text_input_style(p))
                .into(),
            p,
        ),
    ]
    .spacing(10);

    let footer = row![
        space::horizontal(),
        focusable(
            button(text(t!("actions.cancel", locale = loc)).size(13))
                .padding([6, 12])
                .style(theme::secondary_button_style(p))
                .on_press(Message::CloseModal),
            Some(Message::CloseModal),
        ),
        focusable(
            button(text(t!("add_device.btn_submit", locale = loc)).size(13))
                .padding([6, 12])
                .style(theme::primary_button_style(p))
                .on_press(Message::SubmitAddDevice),
            Some(Message::SubmitAddDevice),
        ),
    ]
    .spacing(8);

    modal_shell(
        t!("add_device.title", locale = loc).into_owned(),
        490.0,
        form.error.as_deref(),
        body.into(),
        footer.into(),
        p,
    )
}

fn view_ssh_action_modal<'a>(
    form: &'a SshActionForm,
    loc: &'static str,
    p: &'static QwpPalette,
) -> Element<'a, Message> {
    let (title, desc, confirm_label, is_danger) = match form.action {
        SshDialogAction::StartServer => (
            t!(
                "ssh_action.title_start_server",
                locale = loc,
                name = &form.device_name
            ),
            t!("ssh_action.desc_start_server", locale = loc),
            t!("ssh_action.btn_start_server", locale = loc),
            false,
        ),
        SshDialogAction::ReissueCerts => (
            t!(
                "ssh_action.title_reissue",
                locale = loc,
                name = &form.device_name
            ),
            t!("ssh_action.desc_reissue", locale = loc),
            t!("ssh_action.btn_reissue_certs", locale = loc),
            false,
        ),
        SshDialogAction::RemoveDevice => (
            t!(
                "ssh_action.title_remove",
                locale = loc,
                name = &form.device_name
            ),
            t!("ssh_action.desc_remove", locale = loc),
            t!("ssh_action.btn_remove_device", locale = loc),
            true,
        ),
    };

    let mut body = column![
        desc_card(desc, p),
        copyable_target_row(
            t!("ssh_action.lbl_target", locale = loc),
            &form.target_display,
            loc,
            p,
        ),
        labeled_row_with_info(
            t!("add_device.lbl_ssh_password", locale = loc),
            Some(t!("add_device.tip_ssh_password", locale = loc)),
            text_input("", &form.ssh_password)
                .id(Id::new(ID_SSH_ACTION_PASSWORD))
                .secure(true)
                .on_input(Message::SshActionPasswordChanged)
                .on_submit(Message::SubmitSshAction)
                .padding([6, 9])
                .size(13)
                .width(Length::Fill)
                .style(theme::text_input_style(p))
                .into(),
            p,
        ),
    ]
    .spacing(10);

    if form.action == SshDialogAction::RemoveDevice {
        body = body.push(
            focusable(
                checkbox(form.force_local_remove)
                    .label(t!("ssh_action.chk_force_local_remove", locale = loc))
                    .text_size(13)
                    .size(16)
                    .spacing(8)
                    .on_toggle(Message::SshActionForceLocalToggled)
                    .style(theme::checkbox_style(p)),
                Some(Message::SshActionForceLocalToggled(!form.force_local_remove)),
            )
            .border_radius(5.0)
            .ring_outset(3.0),
        );
    }

    let confirm_btn = focusable(
        button(text(confirm_label).size(13))
            .padding([6, 12])
            .style(move |t, s| {
                if is_danger {
                    theme::danger_button_style(p)(t, s)
                } else {
                    theme::primary_button_style(p)(t, s)
                }
            })
            .on_press(Message::SubmitSshAction),
        Some(Message::SubmitSshAction),
    );

    let footer = row![
        space::horizontal(),
        focusable(
            button(text(t!("actions.cancel", locale = loc)).size(13))
                .padding([6, 12])
                .style(theme::secondary_button_style(p))
                .on_press(Message::CloseModal),
            Some(Message::CloseModal),
        ),
        confirm_btn,
    ]
    .spacing(8);

    modal_shell(
        title.into_owned(),
        490.0,
        form.error.as_deref(),
        body.into(),
        footer.into(),
        p,
    )
}

fn section_heading<'a>(
    label: impl text::IntoFragment<'a>,
    p: &'static QwpPalette,
) -> Element<'a, Message> {
    text(label)
        .size(12)
        .font(Font {
            weight: iced::font::Weight::Bold,
            ..Font::DEFAULT
        })
        .color(p.text_secondary)
        .into()
}

fn view_device_settings_modal<'a>(
    form: &'a DeviceSettingsForm,
    loc: &'static str,
    p: &'static QwpPalette,
) -> Element<'a, Message> {
    let (ph_compress, ph_video, ph_threads, ph_bulk, ph_bitrate) =
        profile_default_placeholders(form.profile);

    let profile_options = ProfileChoice::options(loc);
    let profile_selected = Some(ProfileChoice::from_preset(form.profile, loc));
    let profile_pick = focusable(
        pick_list(profile_options, profile_selected, |c| {
            Message::DevSettingsProfileChanged(c.preset)
        })
        .width(Length::Fill)
        .padding([5, 10])
        .text_size(13)
        .style(theme::pick_list_style(p))
        .menu_style(theme::pick_list_menu_style(p)),
        Some(Message::DevSettingsProfileChanged(cycle_profile_preset(
            form.profile,
        ))),
    )
    .on_arrow_up(Some(Message::DevSettingsProfileChanged(
        step_profile_preset(form.profile, true),
    )))
    .on_arrow_down(Some(Message::DevSettingsProfileChanged(
        step_profile_preset(form.profile, false),
    )))
    .border_radius(6.0);

    let audio_options = AudioChoice::options(loc);
    let audio_selected = Some(AudioChoice::from_mode(form.audio, loc));
    let audio_pick = focusable(
        pick_list(audio_options, audio_selected, |c| {
            Message::DevSettingsAudioChanged(c.mode)
        })
        .width(Length::Fill)
        .padding([5, 10])
        .text_size(13)
        .style(theme::pick_list_style(p))
        .menu_style(theme::pick_list_menu_style(p)),
        Some(Message::DevSettingsAudioChanged(cycle_audio_mode(
            form.audio,
        ))),
    )
    .on_arrow_up(Some(Message::DevSettingsAudioChanged(step_audio_mode(
        form.audio, true,
    ))))
    .on_arrow_down(Some(Message::DevSettingsAudioChanged(step_audio_mode(
        form.audio, false,
    ))))
    .border_radius(6.0);

    let body = column![
        copyable_target_row(
            t!("ssh_action.lbl_target", locale = loc),
            &form.target_display,
            loc,
            p,
        ),
        labeled_row_with_info(
            t!("add_device.lbl_remote_bin", locale = loc),
            Some(t!("add_device.tip_remote_bin", locale = loc)),
            text_input("quic-waypipe-server", &form.remote_bin)
                .id(Id::new(ID_DEV_SET_REMOTE_BIN))
                .on_input(Message::DevSettingsRemoteBinChanged)
                .padding([6, 9])
                .size(13)
                .width(Length::Fill)
                .style(theme::text_input_style(p))
                .into(),
            p,
        ),
        labeled_row_with_info(
            t!("device_settings.lbl_profile", locale = loc),
            Some(t!("device_settings.tip_profile", locale = loc)),
            profile_pick.into(),
            p,
        ),
        labeled_row_with_info(
            t!("options.lbl_bulk_threshold", locale = loc),
            Some(t!("options.tip_bulk_threshold", locale = loc)),
            text_input(&ph_bulk, &form.bulk_threshold_kb)
                .id(Id::new(ID_DEV_SET_BULK))
                .on_input(Message::DevSettingsBulkChanged)
                .padding([6, 9])
                .size(13)
                .width(Length::Fill)
                .style(theme::text_input_style(p))
                .into(),
            p,
        ),
        labeled_row_with_info(
            t!("device_settings.lbl_single_stream", locale = loc),
            None,
            focusable(
                checkbox(form.single_stream)
                    .label(t!("device_settings.chk_single_stream", locale = loc))
                    .text_size(13)
                    .size(16)
                    .spacing(8)
                    .on_toggle(Message::DevSettingsSingleStreamToggled)
                    .style(theme::checkbox_style(p)),
                Some(Message::DevSettingsSingleStreamToggled(
                    !form.single_stream,
                )),
            )
            .border_radius(5.0)
            .ring_outset(3.0)
            .into(),
            p,
        ),
        rule::horizontal(1).style(theme::rule_style(p)),
        section_heading(t!("device_settings.section_app_defaults", locale = loc), p),
        labeled_row_with_info(
            t!("device_settings.lbl_compress", locale = loc),
            Some(t!("device_settings.tip_compress", locale = loc)),
            text_input(&ph_compress, &form.compress)
                .id(Id::new(ID_DEV_SET_COMPRESS))
                .on_input(Message::DevSettingsCompressChanged)
                .padding([6, 9])
                .size(13)
                .width(Length::Fill)
                .style(theme::text_input_style(p))
                .into(),
            p,
        ),
        labeled_row_with_info(
            t!("device_settings.lbl_video", locale = loc),
            Some(t!("device_settings.tip_video", locale = loc)),
            text_input(&ph_video, &form.video)
                .id(Id::new(ID_DEV_SET_VIDEO))
                .on_input(Message::DevSettingsVideoChanged)
                .padding([6, 9])
                .size(13)
                .width(Length::Fill)
                .style(theme::text_input_style(p))
                .into(),
            p,
        ),
        labeled_row_with_info(
            t!("device_settings.lbl_no_gpu", locale = loc),
            None,
            focusable(
                checkbox(form.no_gpu)
                    .label(t!("device_settings.chk_no_gpu", locale = loc))
                    .text_size(13)
                    .size(16)
                    .spacing(8)
                    .on_toggle(Message::DevSettingsNoGpuToggled)
                    .style(theme::checkbox_style(p)),
                Some(Message::DevSettingsNoGpuToggled(!form.no_gpu)),
            )
            .border_radius(5.0)
            .ring_outset(3.0)
            .into(),
            p,
        ),
        labeled_row_with_info(
            t!("device_settings.lbl_threads", locale = loc),
            Some(t!("device_settings.tip_threads", locale = loc)),
            text_input(&ph_threads, &form.threads)
                .id(Id::new(ID_DEV_SET_THREADS))
                .on_input(Message::DevSettingsThreadsChanged)
                .padding([6, 9])
                .size(13)
                .width(Length::Fill)
                .style(theme::text_input_style(p))
                .into(),
            p,
        ),
        labeled_row_with_info(
            t!("device_settings.lbl_xwayland", locale = loc),
            None,
            focusable(
                checkbox(form.xwayland)
                    .label(t!("device_settings.chk_xwayland", locale = loc))
                    .text_size(13)
                    .size(16)
                    .spacing(8)
                    .on_toggle(Message::DevSettingsXwaylandToggled)
                    .style(theme::checkbox_style(p)),
                Some(Message::DevSettingsXwaylandToggled(!form.xwayland)),
            )
            .border_radius(5.0)
            .ring_outset(3.0)
            .into(),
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
            focusable(
                checkbox(form.audio_mic)
                    .label(t!("options.chk_audio_mic", locale = loc))
                    .text_size(13)
                    .size(16)
                    .spacing(8)
                    .on_toggle(Message::DevSettingsAudioMicToggled)
                    .style(theme::checkbox_style(p)),
                Some(Message::DevSettingsAudioMicToggled(!form.audio_mic)),
            )
            .border_radius(5.0)
            .ring_outset(3.0)
            .into(),
            p,
        ),
        labeled_row_with_info(
            t!("options.lbl_audio_bitrate", locale = loc),
            Some(t!("options.tip_audio_bitrate", locale = loc)),
            text_input(&ph_bitrate, &form.audio_bitrate_kbps)
                .id(Id::new(ID_DEV_SET_AUDIO_BITRATE))
                .on_input(Message::DevSettingsAudioBitrateChanged)
                .padding([6, 9])
                .size(13)
                .width(Length::Fill)
                .style(theme::text_input_style(p))
                .into(),
            p,
        ),
    ]
    .spacing(10);

    let footer = row![
        space::horizontal(),
        focusable(
            button(text(t!("actions.cancel", locale = loc)).size(13))
                .padding([6, 12])
                .style(theme::secondary_button_style(p))
                .on_press(Message::CloseModal),
            Some(Message::CloseModal),
        ),
        focusable(
            button(text(t!("device_settings.btn_save", locale = loc)).size(13))
                .padding([6, 12])
                .style(theme::primary_button_style(p))
                .on_press(Message::SubmitDeviceSettings),
            Some(Message::SubmitDeviceSettings),
        ),
    ]
    .spacing(8);

    modal_shell(
        t!(
            "device_settings.title",
            locale = loc,
            name = &form.device_name
        )
        .into_owned(),
        520.0,
        form.error.as_deref(),
        body.into(),
        footer.into(),
        p,
    )
}

fn view_about_modal<'a>(loc: &'static str, p: &'static QwpPalette) -> Element<'a, Message> {
    let url_str = t!("app.placeholder_url", locale = loc).into_owned();
    let open_url_msg = Message::OpenUrl(url_str.clone());
    let info_card = container(
        column![
            text(APP_NAME)
                .size(18)
                .font(Font {
                    weight: iced::font::Weight::Bold,
                    ..Font::DEFAULT
                })
                .color(p.text_header),
            text(t!(
                "about.version",
                locale = loc,
                version = env!("CARGO_PKG_VERSION")
            ))
            .size(12)
            .color(p.text_muted),
            text(t!("app.description", locale = loc))
                .size(13)
                .color(p.text_secondary),
            focusable(
                button(text(url_str).size(13))
                    .padding([2, 4])
                    .style(theme::link_button_style(p))
                    .on_press(open_url_msg.clone()),
                Some(open_url_msg),
            )
            .border_radius(5.0),
        ]
        .spacing(8),
    )
    .width(Length::Fill)
    .padding(14)
    .style(theme::card_style(p));

    let footer = row![
        space::horizontal(),
        focusable(
            button(text(t!("actions.close", locale = loc)).size(13))
                .padding([6, 12])
                .style(theme::primary_button_style(p))
                .on_press(Message::CloseModal),
            Some(Message::CloseModal),
        )
        .id(Id::new(ID_ABOUT_CLOSE_BTN)),
    ]
    .align_y(Alignment::Center);

    modal_shell(
        t!("menu.about", locale = loc).into_owned(),
        420.0,
        None,
        container(info_card)
            .align_x(Horizontal::Left)
            .align_y(Vertical::Top)
            .into(),
        footer.into(),
        p,
    )
}

fn view_confirm_restart_server_modal<'a>(
    state: &'a ConfirmRestartServerState,
    loc: &'static str,
    p: &'static QwpPalette,
) -> Element<'a, Message> {
    let apps = if state.active_labels.is_empty() {
        "-".to_string()
    } else {
        state.active_labels.join(", ")
    };
    let count_str = state.active_count.to_string();
    let title = t!(
        "ssh_action.title_confirm_restart",
        locale = loc,
        name = &state.device_name
    );
    let (desc, confirm_label) = match state.action {
        RestartConfirmAction::StartServer => (
            t!(
                "ssh_action.desc_confirm_restart",
                locale = loc,
                name = &state.device_name,
                count = &count_str,
                apps = &apps
            ),
            t!("ssh_action.btn_confirm_restart", locale = loc),
        ),
        RestartConfirmAction::ReissueCerts => (
            t!(
                "ssh_action.desc_confirm_reissue",
                locale = loc,
                name = &state.device_name,
                count = &count_str,
                apps = &apps
            ),
            t!("ssh_action.btn_confirm_reissue", locale = loc),
        ),
    };

    let body = column![desc_card(desc, p)].spacing(10);
    let footer = row![
        space::horizontal(),
        focusable(
            button(text(t!("actions.cancel", locale = loc)).size(13))
                .padding([6, 12])
                .style(theme::secondary_button_style(p))
                .on_press(Message::CloseModal),
            Some(Message::CloseModal),
        ),
        focusable(
            button(text(confirm_label).size(13))
                .padding([6, 12])
                .style(theme::danger_button_style(p))
                .on_press(Message::ConfirmRestartServer),
            Some(Message::ConfirmRestartServer),
        ),
    ]
    .spacing(8);

    modal_shell(
        title.into_owned(),
        490.0,
        None,
        body.into(),
        footer.into(),
        p,
    )
}

fn view_launch_bench_modal<'a>(
    form: &'a BenchLaunchForm,
    loc: &'static str,
    p: &'static QwpPalette,
) -> Element<'a, Message> {
    let mode_options = BenchBufferModeChoice::options(loc);
    let mode_selected = Some(BenchBufferModeChoice::from_mode(form.mode, loc));
    let mode_pick = focusable(
        pick_list(mode_options, mode_selected, |c| {
            Message::BenchModeChanged(c.mode)
        })
        .width(Length::Fill)
        .padding([5, 10])
        .text_size(13)
        .style(theme::pick_list_style(p))
        .menu_style(theme::pick_list_menu_style(p)),
        Some(Message::BenchModeChanged(cycle_bench_buffer_mode(
            form.mode,
        ))),
    )
    .on_arrow_up(Some(Message::BenchModeChanged(step_bench_buffer_mode(
        form.mode, true,
    ))))
    .on_arrow_down(Some(Message::BenchModeChanged(step_bench_buffer_mode(
        form.mode, false,
    ))))
    .border_radius(6.0);

    let pattern_options = BenchLoadPatternChoice::options(loc);
    let pattern_selected = Some(BenchLoadPatternChoice::from_pattern(form.pattern, loc));
    let pattern_pick = focusable(
        pick_list(pattern_options, pattern_selected, |c| {
            Message::BenchPatternChanged(c.pattern)
        })
        .width(Length::Fill)
        .padding([5, 10])
        .text_size(13)
        .style(theme::pick_list_style(p))
        .menu_style(theme::pick_list_menu_style(p)),
        Some(Message::BenchPatternChanged(cycle_bench_load_pattern(
            form.pattern,
        ))),
    )
    .on_arrow_up(Some(Message::BenchPatternChanged(step_bench_load_pattern(
        form.pattern,
        true,
    ))))
    .on_arrow_down(Some(Message::BenchPatternChanged(
        step_bench_load_pattern(form.pattern, false),
    )))
    .border_radius(6.0);

    let res_options = BenchResolutionChoice::options(loc);
    let res_selected = Some(BenchResolutionChoice::from_resolution(form.resolution, loc));
    let res_pick = focusable(
        pick_list(res_options, res_selected, |c| {
            Message::BenchResolutionChanged(c.resolution)
        })
        .width(Length::Fill)
        .padding([5, 10])
        .text_size(13)
        .style(theme::pick_list_style(p))
        .menu_style(theme::pick_list_menu_style(p)),
        Some(Message::BenchResolutionChanged(cycle_bench_resolution(
            form.resolution,
        ))),
    )
    .on_arrow_up(Some(Message::BenchResolutionChanged(
        step_bench_resolution(form.resolution, true),
    )))
    .on_arrow_down(Some(Message::BenchResolutionChanged(
        step_bench_resolution(form.resolution, false),
    )))
    .border_radius(6.0);

    let pacing_options = BenchPacingModeChoice::options(loc);
    let pacing_selected = Some(BenchPacingModeChoice::from_pacing(form.pacing, loc));
    let pacing_pick = focusable(
        pick_list(pacing_options, pacing_selected, |c| {
            Message::BenchPacingChanged(c.pacing)
        })
        .width(Length::Fill)
        .padding([5, 10])
        .text_size(13)
        .style(theme::pick_list_style(p))
        .menu_style(theme::pick_list_menu_style(p)),
        Some(Message::BenchPacingChanged(cycle_bench_pacing_mode(
            form.pacing,
        ))),
    )
    .on_arrow_up(Some(Message::BenchPacingChanged(step_bench_pacing_mode(
        form.pacing,
        true,
    ))))
    .on_arrow_down(Some(Message::BenchPacingChanged(step_bench_pacing_mode(
        form.pacing,
        false,
    ))))
    .border_radius(6.0);

    let body = column![
        copyable_target_row(
            t!("ssh_action.lbl_target", locale = loc),
            &form.target_display,
            loc,
            p,
        ),
        section_heading(t!("bench_launch.section_bench_options", locale = loc), p),
        labeled_row_with_info(
            t!("bench_launch.lbl_mode", locale = loc),
            Some(t!("bench_launch.tip_mode", locale = loc)),
            mode_pick.into(),
            p,
        ),
        labeled_row_with_info(
            t!("bench_launch.lbl_pattern", locale = loc),
            Some(t!("bench_launch.tip_pattern", locale = loc)),
            pattern_pick.into(),
            p,
        ),
        labeled_row_with_info(
            t!("bench_launch.lbl_resolution", locale = loc),
            Some(t!("bench_launch.tip_resolution", locale = loc)),
            res_pick.into(),
            p,
        ),
        labeled_row_with_info(
            t!("bench_launch.lbl_fps", locale = loc),
            Some(t!("bench_launch.tip_fps", locale = loc)),
            text_input("60", &form.fps)
                .id(Id::new(ID_BENCH_FPS))
                .on_input(Message::BenchFpsChanged)
                .padding([6, 9])
                .size(13)
                .width(Length::Fill)
                .style(theme::text_input_style(p))
                .into(),
            p,
        ),
        labeled_row_with_info(
            t!("bench_launch.lbl_pacing", locale = loc),
            Some(t!("bench_launch.tip_pacing", locale = loc)),
            pacing_pick.into(),
            p,
        ),
        labeled_row_with_info(
            t!("bench_launch.lbl_duration", locale = loc),
            Some(t!("bench_launch.tip_duration", locale = loc)),
            text_input(&t!("bench_launch.ph_duration", locale = loc), &form.duration_secs)
                .id(Id::new(ID_BENCH_DURATION))
                .on_input(Message::BenchDurationChanged)
                .padding([6, 9])
                .size(13)
                .width(Length::Fill)
                .style(theme::text_input_style(p))
                .into(),
            p,
        ),
        labeled_row_with_info(
            t!("bench_launch.lbl_strict_mode", locale = loc),
            Some(t!("bench_launch.tip_strict_mode", locale = loc)),
            focusable(
                checkbox(form.strict_mode)
                    .label(t!("bench_launch.chk_enabled", locale = loc))
                    .text_size(13)
                    .size(16)
                    .spacing(8)
                    .on_toggle(Message::BenchStrictModeToggled)
                    .style(theme::checkbox_style(p)),
                Some(Message::BenchStrictModeToggled(!form.strict_mode)),
            )
            .border_radius(5.0)
            .ring_outset(3.0)
            .into(),
            p,
        ),
        labeled_row_with_info(
            t!("bench_launch.lbl_show_graph", locale = loc),
            Some(t!("bench_launch.tip_show_graph", locale = loc)),
            focusable(
                checkbox(form.show_graph)
                    .label(t!("bench_launch.chk_enabled", locale = loc))
                    .text_size(13)
                    .size(16)
                    .spacing(8)
                    .on_toggle(Message::BenchShowGraphToggled)
                    .style(theme::checkbox_style(p)),
                Some(Message::BenchShowGraphToggled(!form.show_graph)),
            )
            .border_radius(5.0)
            .ring_outset(3.0)
            .into(),
            p,
        ),
        labeled_row_with_info(
            t!("bench_launch.lbl_show_hud_controls", locale = loc),
            Some(t!("bench_launch.tip_show_hud_controls", locale = loc)),
            focusable(
                checkbox(form.show_hud_controls)
                    .label(t!("bench_launch.chk_enabled", locale = loc))
                    .text_size(13)
                    .size(16)
                    .spacing(8)
                    .on_toggle(Message::BenchShowHudControlsToggled)
                    .style(theme::checkbox_style(p)),
                Some(Message::BenchShowHudControlsToggled(!form.show_hud_controls)),
            )
            .border_radius(5.0)
            .ring_outset(3.0)
            .into(),
            p,
        ),
        rule::horizontal(1).style(theme::rule_style(p)),
        section_heading(t!("bench_launch.section_waypipe_overrides", locale = loc), p),
        labeled_row_with_info(
            t!("device_settings.lbl_compress", locale = loc),
            Some(t!("device_settings.tip_compress", locale = loc)),
            text_input(&form.ph_compress, &form.compress)
                .id(Id::new(ID_BENCH_COMPRESS))
                .on_input(Message::BenchCompressChanged)
                .padding([6, 9])
                .size(13)
                .width(Length::Fill)
                .style(theme::text_input_style(p))
                .into(),
            p,
        ),
        labeled_row_with_info(
            t!("device_settings.lbl_video", locale = loc),
            Some(t!("device_settings.tip_video", locale = loc)),
            text_input(&form.ph_video, &form.video)
                .id(Id::new(ID_BENCH_VIDEO))
                .on_input(Message::BenchVideoChanged)
                .padding([6, 9])
                .size(13)
                .width(Length::Fill)
                .style(theme::text_input_style(p))
                .into(),
            p,
        ),
        labeled_row_with_info(
            t!("device_settings.lbl_no_gpu", locale = loc),
            None,
            focusable(
                checkbox(form.no_gpu)
                    .label(t!("device_settings.chk_no_gpu", locale = loc))
                    .text_size(13)
                    .size(16)
                    .spacing(8)
                    .on_toggle(Message::BenchNoGpuToggled)
                    .style(theme::checkbox_style(p)),
                Some(Message::BenchNoGpuToggled(!form.no_gpu)),
            )
            .border_radius(5.0)
            .ring_outset(3.0)
            .into(),
            p,
        ),
        labeled_row_with_info(
            t!("device_settings.lbl_threads", locale = loc),
            Some(t!("device_settings.tip_threads", locale = loc)),
            text_input(&form.ph_threads, &form.threads)
                .id(Id::new(ID_BENCH_THREADS))
                .on_input(Message::BenchThreadsChanged)
                .padding([6, 9])
                .size(13)
                .width(Length::Fill)
                .style(theme::text_input_style(p))
                .into(),
            p,
        ),
    ]
    .spacing(10);

    let footer = row![
        space::horizontal(),
        focusable(
            button(text(t!("actions.cancel", locale = loc)).size(13))
                .padding([6, 12])
                .style(theme::secondary_button_style(p))
                .on_press(Message::CloseModal),
            Some(Message::CloseModal),
        ),
        focusable(
            button(text(t!("bench_launch.btn_launch", locale = loc)).size(13))
                .padding([6, 12])
                .style(theme::primary_button_style(p))
                .on_press(Message::SubmitLaunchBench),
            Some(Message::SubmitLaunchBench),
        ),
    ]
    .spacing(8);

    modal_shell(
        t!(
            "bench_launch.title",
            locale = loc,
            name = &form.device_name
        )
        .into_owned(),
        520.0,
        form.error.as_deref(),
        body.into(),
        footer.into(),
        p,
    )
}

pub fn view_modal_overlay<'a>(
    app: &'a GuiApp,
    loc: &'static str,
    p: &'static QwpPalette,
) -> Option<Element<'a, Message>> {
    match &app.modal {
        ModalState::None => None,
        ModalState::AddDevice(form) => Some(view_add_device_modal(form, loc, p)),
        ModalState::SshAction(form) => Some(view_ssh_action_modal(form, loc, p)),
        ModalState::ConfirmRestartServer(state) => {
            Some(view_confirm_restart_server_modal(state, loc, p))
        }
        ModalState::DeviceSettings(form) => Some(view_device_settings_modal(form, loc, p)),
        ModalState::LaunchBench(form) => Some(view_launch_bench_modal(form, loc, p)),
        ModalState::About => Some(view_about_modal(loc, p)),
    }
}
