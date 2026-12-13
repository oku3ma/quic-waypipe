use iced::border::Radius;
use iced::theme::{self, Palette};
use iced::widget::{
    button, checkbox, container, overlay::menu, pick_list, rule, scrollable, text_editor,
    text_input,
};
use iced::{color, Background, Border, Color, Shadow, Theme, Vector};

use crate::ui_prefs::ThemeMode;

/// Color tokens ported directly from the original GTK 4 dark and light stylesheets.
#[derive(Debug, Clone, Copy)]
pub struct QwpPalette {
    pub is_dark: bool,
    pub root_bg: Color,
    pub header_bg: Color,
    pub pane_bg: Color,
    pub pane_center_bg: Color,
    pub card_bg: Color,
    pub card_border: Color,
    pub row_bg: Color,
    pub row_border: Color,
    pub row_hover_bg: Color,
    pub row_hover_border: Color,
    pub row_selected_bg: Color,
    pub row_selected_border: Color,
    pub text_header: Color,
    pub text_primary: Color,
    pub text_secondary: Color,
    pub text_muted: Color,
    pub text_placeholder: Color,
    pub primary: Color,
    pub primary_hover: Color,
    pub secondary_bg: Color,
    pub secondary_hover_bg: Color,
    pub secondary_border: Color,
    pub danger_bg: Color,
    pub danger_hover_bg: Color,
    pub danger_text: Color,
    pub danger_border: Color,
    pub installed_bg: Color,
    pub installed_border: Color,
    pub installed_text: Color,
    pub uninstalled_bg: Color,
    pub uninstalled_border: Color,
    pub uninstalled_text: Color,
    pub warning_bg: Color,
    pub warning_border: Color,
    pub warning_text: Color,
    pub input_bg: Color,
    pub input_border: Color,
    pub input_focus_border: Color,
    pub popover_bg: Color,
    pub popover_border: Color,
    pub menu_hover_bg: Color,
    pub menu_hover_text: Color,
    pub log_panel_bg: Color,
    pub log_view_bg: Color,
    pub log_view_text: Color,
    pub status_dot: Color,
    pub status_dot_error: Color,
    pub status_text: Color,
    pub status_text_error: Color,
    pub separator: Color,
    pub info_icon: Color,
    pub link: Color,
    pub scrollbar_thumb: Color,
    pub scrollbar_thumb_hover: Color,
    pub tooltip_bg: Color,
    pub tooltip_border: Color,
    pub modal_backdrop: Color,
    pub selection_bg: Color,
}

impl QwpPalette {
    pub const DARK: Self = Self {
        is_dark: true,
        root_bg: color!(0x0f1117),
        header_bg: color!(0x131620),
        pane_bg: color!(0x161922),
        pane_center_bg: color!(0x13161f),
        card_bg: color!(0x1c202c),
        card_border: Color::from_rgba(1.0, 1.0, 1.0, 0.07),
        row_bg: color!(0x1b1f2a),
        row_border: Color::from_rgba(1.0, 1.0, 1.0, 0.06),
        row_hover_bg: color!(0x212636),
        row_hover_border: Color::from_rgba(1.0, 1.0, 1.0, 0.14),
        row_selected_bg: color!(0x22304a),
        row_selected_border: color!(0x4f8cff),
        text_header: color!(0xf8fafc),
        text_primary: color!(0xf1f5f9),
        text_secondary: color!(0xe2e8f0),
        text_muted: color!(0x94a3b8),
        text_placeholder: color!(0x64748b),
        primary: color!(0x3b82f6),
        primary_hover: color!(0x2563eb),
        secondary_bg: color!(0x232836),
        secondary_hover_bg: color!(0x2c3345),
        secondary_border: Color::from_rgba(1.0, 1.0, 1.0, 0.10),
        danger_bg: Color::from_rgba(239.0 / 255.0, 68.0 / 255.0, 68.0 / 255.0, 0.16),
        danger_hover_bg: Color::from_rgba(239.0 / 255.0, 68.0 / 255.0, 68.0 / 255.0, 0.28),
        danger_text: color!(0xfca5a5),
        danger_border: Color::from_rgba(239.0 / 255.0, 68.0 / 255.0, 68.0 / 255.0, 0.35),
        installed_bg: Color::from_rgba(52.0 / 255.0, 211.0 / 255.0, 153.0 / 255.0, 0.16),
        installed_border: Color::from_rgba(52.0 / 255.0, 211.0 / 255.0, 153.0 / 255.0, 0.38),
        installed_text: color!(0x6ee7b7),
        uninstalled_bg: Color::from_rgba(148.0 / 255.0, 163.0 / 255.0, 184.0 / 255.0, 0.12),
        uninstalled_border: Color::from_rgba(148.0 / 255.0, 163.0 / 255.0, 184.0 / 255.0, 0.25),
        uninstalled_text: color!(0xcbd5e1),
        warning_bg: Color::from_rgba(245.0 / 255.0, 158.0 / 255.0, 11.0 / 255.0, 0.16),
        warning_border: Color::from_rgba(245.0 / 255.0, 158.0 / 255.0, 11.0 / 255.0, 0.42),
        warning_text: color!(0xfcd34d),
        input_bg: color!(0x11141c),
        input_border: Color::from_rgba(1.0, 1.0, 1.0, 0.10),
        input_focus_border: color!(0x4f8cff),
        popover_bg: color!(0x1c202c),
        popover_border: Color::from_rgba(1.0, 1.0, 1.0, 0.12),
        menu_hover_bg: color!(0x273044),
        menu_hover_text: color!(0xf8fafc),
        log_panel_bg: color!(0x0d1017),
        log_view_bg: color!(0x0b0e14),
        log_view_text: color!(0xcbd5e1),
        status_dot: color!(0x3b82f6),
        status_dot_error: color!(0xef4444),
        status_text: color!(0xcbd5e1),
        status_text_error: color!(0xfca5a5),
        separator: Color::from_rgba(1.0, 1.0, 1.0, 0.08),
        info_icon: color!(0x94a3b8),
        link: color!(0x60a5fa),
        scrollbar_thumb: Color::from_rgba(148.0 / 255.0, 163.0 / 255.0, 184.0 / 255.0, 0.30),
        scrollbar_thumb_hover: Color::from_rgba(148.0 / 255.0, 163.0 / 255.0, 184.0 / 255.0, 0.50),
        tooltip_bg: color!(0x1c202c),
        tooltip_border: Color::from_rgba(1.0, 1.0, 1.0, 0.18),
        modal_backdrop: Color::from_rgba(0.0, 0.0, 0.0, 0.58),
        selection_bg: Color::from_rgba(59.0 / 255.0, 130.0 / 255.0, 246.0 / 255.0, 0.35),
    };

    pub const LIGHT: Self = Self {
        is_dark: false,
        root_bg: color!(0xf8fafc),
        header_bg: color!(0xffffff),
        pane_bg: color!(0xf1f5f9),
        pane_center_bg: color!(0xf8fafc),
        card_bg: color!(0xffffff),
        card_border: Color::from_rgba(15.0 / 255.0, 23.0 / 255.0, 42.0 / 255.0, 0.10),
        row_bg: color!(0xffffff),
        row_border: Color::from_rgba(15.0 / 255.0, 23.0 / 255.0, 42.0 / 255.0, 0.08),
        row_hover_bg: color!(0xf1f5f9),
        row_hover_border: Color::from_rgba(15.0 / 255.0, 23.0 / 255.0, 42.0 / 255.0, 0.18),
        row_selected_bg: color!(0xdbeafe),
        row_selected_border: color!(0x2563eb),
        text_header: color!(0x0f172a),
        text_primary: color!(0x0f172a),
        text_secondary: color!(0x1e293b),
        text_muted: color!(0x475569),
        text_placeholder: color!(0x94a3b8),
        primary: color!(0x2563eb),
        primary_hover: color!(0x1d4ed8),
        secondary_bg: color!(0xffffff),
        secondary_hover_bg: color!(0xe2e8f0),
        secondary_border: Color::from_rgba(15.0 / 255.0, 23.0 / 255.0, 42.0 / 255.0, 0.14),
        danger_bg: Color::from_rgba(239.0 / 255.0, 68.0 / 255.0, 68.0 / 255.0, 0.10),
        danger_hover_bg: Color::from_rgba(239.0 / 255.0, 68.0 / 255.0, 68.0 / 255.0, 0.18),
        danger_text: color!(0xb91c1c),
        danger_border: Color::from_rgba(220.0 / 255.0, 38.0 / 255.0, 38.0 / 255.0, 0.35),
        installed_bg: Color::from_rgba(16.0 / 255.0, 185.0 / 255.0, 129.0 / 255.0, 0.14),
        installed_border: Color::from_rgba(5.0 / 255.0, 150.0 / 255.0, 105.0 / 255.0, 0.35),
        installed_text: color!(0x047857),
        uninstalled_bg: Color::from_rgba(100.0 / 255.0, 116.0 / 255.0, 139.0 / 255.0, 0.10),
        uninstalled_border: Color::from_rgba(100.0 / 255.0, 116.0 / 255.0, 139.0 / 255.0, 0.25),
        uninstalled_text: color!(0x475569),
        warning_bg: Color::from_rgba(245.0 / 255.0, 158.0 / 255.0, 11.0 / 255.0, 0.14),
        warning_border: Color::from_rgba(217.0 / 255.0, 119.0 / 255.0, 6.0 / 255.0, 0.40),
        warning_text: color!(0xb45309),
        input_bg: color!(0xffffff),
        input_border: Color::from_rgba(15.0 / 255.0, 23.0 / 255.0, 42.0 / 255.0, 0.16),
        input_focus_border: color!(0x2563eb),
        popover_bg: color!(0xffffff),
        popover_border: Color::from_rgba(15.0 / 255.0, 23.0 / 255.0, 42.0 / 255.0, 0.14),
        menu_hover_bg: color!(0xeff6ff),
        menu_hover_text: color!(0x1d4ed8),
        log_panel_bg: color!(0xf1f5f9),
        log_view_bg: color!(0xffffff),
        log_view_text: color!(0x1e293b),
        status_dot: color!(0x2563eb),
        status_dot_error: color!(0xdc2626),
        status_text: color!(0x334155),
        status_text_error: color!(0xb91c1c),
        separator: Color::from_rgba(15.0 / 255.0, 23.0 / 255.0, 42.0 / 255.0, 0.10),
        info_icon: color!(0x64748b),
        link: color!(0x2563eb),
        scrollbar_thumb: Color::from_rgba(100.0 / 255.0, 116.0 / 255.0, 139.0 / 255.0, 0.35),
        scrollbar_thumb_hover: Color::from_rgba(100.0 / 255.0, 116.0 / 255.0, 139.0 / 255.0, 0.55),
        tooltip_bg: color!(0xffffff),
        tooltip_border: color!(0xcbd5e1),
        modal_backdrop: Color::from_rgba(15.0 / 255.0, 23.0 / 255.0, 42.0 / 255.0, 0.40),
        selection_bg: Color::from_rgba(37.0 / 255.0, 99.0 / 255.0, 235.0 / 255.0, 0.22),
    };

    pub fn for_mode(is_dark: bool) -> &'static Self {
        if is_dark {
            &Self::DARK
        } else {
            &Self::LIGHT
        }
    }
}

/// Resolve whether dark mode is active given user preference and OS appearance mode.
pub fn resolve_is_dark(pref: ThemeMode, system_mode: theme::Mode) -> bool {
    match pref {
        ThemeMode::Dark => true,
        ThemeMode::Light => false,
        ThemeMode::System => !matches!(system_mode, theme::Mode::Light),
    }
}

/// Build an Iced [`Theme`] aligned with the active dark/light palette.
pub fn build_iced_theme(is_dark: bool) -> Theme {
    let p = QwpPalette::for_mode(is_dark);
    let palette = Palette {
        background: p.root_bg,
        text: p.text_secondary,
        primary: p.primary,
        success: p.installed_text,
        warning: color!(0xf59e0b),
        danger: p.status_dot_error,
    };
    let name = if is_dark {
        "quic-waypipe Dark"
    } else {
        "quic-waypipe Light"
    };
    Theme::custom(name.to_string(), palette)
}

pub fn header_style(p: &'static QwpPalette) -> impl Fn(&Theme) -> container::Style {
    move |_| container::Style {
        background: Some(Background::Color(p.header_bg)),
        text_color: Some(p.text_header),
        ..Default::default()
    }
}

pub fn pane_style(p: &'static QwpPalette) -> impl Fn(&Theme) -> container::Style {
    move |_| container::Style {
        background: Some(Background::Color(p.pane_bg)),
        text_color: Some(p.text_secondary),
        ..Default::default()
    }
}

pub fn pane_center_style(p: &'static QwpPalette) -> impl Fn(&Theme) -> container::Style {
    move |_| container::Style {
        background: Some(Background::Color(p.pane_center_bg)),
        text_color: Some(p.text_secondary),
        ..Default::default()
    }
}

pub fn card_style(p: &'static QwpPalette) -> impl Fn(&Theme) -> container::Style {
    move |_| container::Style {
        background: Some(Background::Color(p.card_bg)),
        border: Border {
            color: p.card_border,
            width: 1.0,
            radius: Radius::from(8.0),
        },
        text_color: Some(p.text_secondary),
        ..Default::default()
    }
}

pub fn popover_card_style(p: &'static QwpPalette) -> impl Fn(&Theme) -> container::Style {
    move |_| container::Style {
        background: Some(Background::Color(p.popover_bg)),
        border: Border {
            color: p.popover_border,
            width: 1.0,
            radius: Radius::from(8.0),
        },
        shadow: Shadow {
            color: Color::from_rgba(0.0, 0.0, 0.0, if p.is_dark { 0.45 } else { 0.16 }),
            offset: Vector::new(0.0, 4.0),
            blur_radius: 14.0,
        },
        text_color: Some(p.text_secondary),
        ..Default::default()
    }
}

pub fn modal_backdrop_style(p: &'static QwpPalette) -> impl Fn(&Theme) -> container::Style {
    move |_| container::Style {
        background: Some(Background::Color(p.modal_backdrop)),
        ..Default::default()
    }
}

pub fn modal_card_style(p: &'static QwpPalette) -> impl Fn(&Theme) -> container::Style {
    move |_| container::Style {
        background: Some(Background::Color(p.pane_bg)),
        border: Border {
            color: p.popover_border,
            width: 1.0,
            radius: Radius::from(10.0),
        },
        shadow: Shadow {
            color: Color::from_rgba(0.0, 0.0, 0.0, if p.is_dark { 0.55 } else { 0.22 }),
            offset: Vector::new(0.0, 8.0),
            blur_radius: 24.0,
        },
        text_color: Some(p.text_secondary),
        ..Default::default()
    }
}

pub fn error_banner_style(p: &'static QwpPalette) -> impl Fn(&Theme) -> container::Style {
    move |_| container::Style {
        background: Some(Background::Color(p.danger_bg)),
        border: Border {
            color: p.danger_border,
            width: 1.0,
            radius: Radius::from(7.0),
        },
        text_color: Some(p.danger_text),
        ..Default::default()
    }
}

pub fn footer_style(p: &'static QwpPalette) -> impl Fn(&Theme) -> container::Style {
    move |_| container::Style {
        background: Some(Background::Color(p.header_bg)),
        text_color: Some(p.status_text),
        ..Default::default()
    }
}

pub fn log_panel_style(p: &'static QwpPalette) -> impl Fn(&Theme) -> container::Style {
    move |_| container::Style {
        background: Some(Background::Color(p.log_panel_bg)),
        text_color: Some(p.text_secondary),
        ..Default::default()
    }
}

pub fn badge_installed_style(p: &'static QwpPalette) -> impl Fn(&Theme) -> container::Style {
    move |_| container::Style {
        background: Some(Background::Color(p.installed_bg)),
        border: Border {
            color: p.installed_border,
            width: 1.0,
            radius: Radius::from(999.0),
        },
        text_color: Some(p.installed_text),
        ..Default::default()
    }
}

pub fn badge_uninstalled_style(p: &'static QwpPalette) -> impl Fn(&Theme) -> container::Style {
    move |_| container::Style {
        background: Some(Background::Color(p.uninstalled_bg)),
        border: Border {
            color: p.uninstalled_border,
            width: 1.0,
            radius: Radius::from(999.0),
        },
        text_color: Some(p.uninstalled_text),
        ..Default::default()
    }
}

pub fn badge_warning_style(p: &'static QwpPalette) -> impl Fn(&Theme) -> container::Style {
    move |_| container::Style {
        background: Some(Background::Color(p.warning_bg)),
        border: Border {
            color: p.warning_border,
            width: 1.0,
            radius: Radius::from(999.0),
        },
        text_color: Some(p.warning_text),
        ..Default::default()
    }
}

pub fn warning_banner_style(p: &'static QwpPalette) -> impl Fn(&Theme) -> container::Style {
    move |_| container::Style {
        background: Some(Background::Color(p.warning_bg)),
        border: Border {
            color: p.warning_border,
            width: 1.0,
            radius: Radius::from(8.0),
        },
        text_color: Some(p.text_primary),
        ..Default::default()
    }
}

pub fn status_dot_style(
    p: &'static QwpPalette,
    is_error: bool,
) -> impl Fn(&Theme) -> container::Style {
    move |_| container::Style {
        background: Some(Background::Color(if is_error {
            p.status_dot_error
        } else {
            p.status_dot
        })),
        border: Border {
            radius: Radius::from(999.0),
            ..Default::default()
        },
        ..Default::default()
    }
}

pub fn tooltip_style(p: &'static QwpPalette) -> impl Fn(&Theme) -> container::Style {
    move |_| container::Style {
        background: Some(Background::Color(p.tooltip_bg)),
        border: Border {
            color: p.tooltip_border,
            width: 1.0,
            radius: Radius::from(6.0),
        },
        text_color: Some(p.text_primary),
        ..Default::default()
    }
}

pub fn list_row_button_style(
    p: &'static QwpPalette,
    selected: bool,
) -> impl Fn(&Theme, button::Status) -> button::Style {
    move |_, status| {
        let (bg, border_color) = if selected {
            (p.row_selected_bg, p.row_selected_border)
        } else if matches!(status, button::Status::Hovered | button::Status::Pressed) {
            (p.row_hover_bg, p.row_hover_border)
        } else {
            (p.row_bg, p.row_border)
        };
        button::Style {
            background: Some(Background::Color(bg)),
            text_color: p.text_primary,
            border: Border {
                color: border_color,
                width: 1.0,
                radius: Radius::from(8.0),
            },
            ..Default::default()
        }
    }
}

pub fn primary_button_style(
    p: &'static QwpPalette,
) -> impl Fn(&Theme, button::Status) -> button::Style {
    move |_, status| {
        let mut bg = match status {
            button::Status::Hovered | button::Status::Pressed => p.primary_hover,
            _ => p.primary,
        };
        let mut text = Color::WHITE;
        if status == button::Status::Disabled {
            bg.a *= 0.45;
            text.a *= 0.65;
        }
        button::Style {
            background: Some(Background::Color(bg)),
            text_color: text,
            border: Border {
                radius: Radius::from(7.0),
                ..Default::default()
            },
            ..Default::default()
        }
    }
}

pub fn secondary_button_style(
    p: &'static QwpPalette,
) -> impl Fn(&Theme, button::Status) -> button::Style {
    move |_, status| {
        let mut bg = match status {
            button::Status::Hovered | button::Status::Pressed => p.secondary_hover_bg,
            _ => p.secondary_bg,
        };
        let mut text = p.text_secondary;
        let mut border_color = p.secondary_border;
        if status == button::Status::Disabled {
            bg.a *= 0.45;
            text.a *= 0.45;
            border_color.a *= 0.45;
        }
        button::Style {
            background: Some(Background::Color(bg)),
            text_color: text,
            border: Border {
                color: border_color,
                width: 1.0,
                radius: Radius::from(7.0),
            },
            ..Default::default()
        }
    }
}

pub fn danger_button_style(
    p: &'static QwpPalette,
) -> impl Fn(&Theme, button::Status) -> button::Style {
    move |_, status| {
        let mut bg = match status {
            button::Status::Hovered | button::Status::Pressed => p.danger_hover_bg,
            _ => p.danger_bg,
        };
        let mut text = p.danger_text;
        let mut border_color = p.danger_border;
        if status == button::Status::Disabled {
            bg.a *= 0.45;
            text.a *= 0.45;
            border_color.a *= 0.45;
        }
        button::Style {
            background: Some(Background::Color(bg)),
            text_color: text,
            border: Border {
                color: border_color,
                width: 1.0,
                radius: Radius::from(7.0),
            },
            ..Default::default()
        }
    }
}

pub fn ghost_menu_button_style(
    p: &'static QwpPalette,
    open: bool,
) -> impl Fn(&Theme, button::Status) -> button::Style {
    move |_, status| {
        let (bg, border_color) = if open {
            (
                Color::from_rgba(p.primary.r, p.primary.g, p.primary.b, 0.16),
                Color::from_rgba(p.primary.r, p.primary.g, p.primary.b, 0.45),
            )
        } else if matches!(status, button::Status::Hovered | button::Status::Pressed) {
            (
                if p.is_dark {
                    Color::from_rgba(1.0, 1.0, 1.0, 0.07)
                } else {
                    Color::from_rgba(15.0 / 255.0, 23.0 / 255.0, 42.0 / 255.0, 0.06)
                },
                p.secondary_border,
            )
        } else {
            (Color::TRANSPARENT, Color::TRANSPARENT)
        };
        button::Style {
            background: Some(Background::Color(bg)),
            text_color: p.text_header,
            border: Border {
                color: border_color,
                width: 1.0,
                radius: Radius::from(7.0),
            },
            ..Default::default()
        }
    }
}

pub fn menu_item_button_style(
    p: &'static QwpPalette,
    active: bool,
) -> impl Fn(&Theme, button::Status) -> button::Style {
    move |_, status| {
        let hovered = matches!(status, button::Status::Hovered | button::Status::Pressed);
        let (bg, text) = if hovered {
            (p.menu_hover_bg, p.menu_hover_text)
        } else if active {
            (
                Color::from_rgba(p.primary.r, p.primary.g, p.primary.b, 0.12),
                p.text_primary,
            )
        } else {
            (Color::TRANSPARENT, p.text_secondary)
        };
        button::Style {
            background: Some(Background::Color(bg)),
            text_color: text,
            border: Border {
                radius: Radius::from(6.0),
                ..Default::default()
            },
            ..Default::default()
        }
    }
}

pub fn icon_ghost_button_style(
    p: &'static QwpPalette,
) -> impl Fn(&Theme, button::Status) -> button::Style {
    move |_, status| {
        let hovered = matches!(status, button::Status::Hovered | button::Status::Pressed);
        let bg = if hovered {
            if p.is_dark {
                Color::from_rgba(1.0, 1.0, 1.0, 0.08)
            } else {
                Color::from_rgba(15.0 / 255.0, 23.0 / 255.0, 42.0 / 255.0, 0.07)
            }
        } else {
            Color::TRANSPARENT
        };
        button::Style {
            background: Some(Background::Color(bg)),
            text_color: if hovered { p.primary } else { p.text_muted },
            border: Border {
                radius: Radius::from(6.0),
                ..Default::default()
            },
            ..Default::default()
        }
    }
}

pub fn link_button_style(
    p: &'static QwpPalette,
) -> impl Fn(&Theme, button::Status) -> button::Style {
    move |_, status| {
        let hovered = matches!(status, button::Status::Hovered | button::Status::Pressed);
        button::Style {
            background: Some(Background::Color(if hovered {
                Color::from_rgba(p.link.r, p.link.g, p.link.b, 0.10)
            } else {
                Color::TRANSPARENT
            })),
            text_color: p.link,
            border: Border {
                radius: Radius::from(5.0),
                ..Default::default()
            },
            ..Default::default()
        }
    }
}

pub fn text_input_style(
    p: &'static QwpPalette,
) -> impl Fn(&Theme, text_input::Status) -> text_input::Style {
    move |_, status| {
        let border_color = match status {
            text_input::Status::Focused { .. } => p.input_focus_border,
            text_input::Status::Hovered => p.row_hover_border,
            _ => p.input_border,
        };
        text_input::Style {
            background: Background::Color(p.input_bg),
            border: Border {
                color: border_color,
                width: 1.0,
                radius: Radius::from(6.0),
            },
            icon: p.text_muted,
            placeholder: p.text_placeholder,
            value: p.text_primary,
            selection: p.selection_bg,
        }
    }
}

pub fn pick_list_style(
    p: &'static QwpPalette,
) -> impl Fn(&Theme, pick_list::Status) -> pick_list::Style {
    move |_, status| {
        let (bg, border_color) = match status {
            pick_list::Status::Hovered | pick_list::Status::Opened { .. } => {
                (p.row_hover_bg, p.row_hover_border)
            }
            _ => (p.input_bg, p.input_border),
        };
        pick_list::Style {
            text_color: p.text_primary,
            placeholder_color: p.text_placeholder,
            handle_color: p.text_muted,
            background: Background::Color(bg),
            border: Border {
                color: border_color,
                width: 1.0,
                radius: Radius::from(6.0),
            },
        }
    }
}

pub fn pick_list_menu_style(p: &'static QwpPalette) -> impl Fn(&Theme) -> menu::Style {
    move |_| menu::Style {
        background: Background::Color(p.popover_bg),
        border: Border {
            color: p.popover_border,
            width: 1.0,
            radius: Radius::from(8.0),
        },
        text_color: p.text_secondary,
        selected_text_color: if p.is_dark { p.text_header } else { p.primary },
        selected_background: Background::Color(p.row_selected_bg),
        shadow: Shadow {
            color: Color::from_rgba(0.0, 0.0, 0.0, if p.is_dark { 0.4 } else { 0.14 }),
            offset: Vector::new(0.0, 3.0),
            blur_radius: 10.0,
        },
    }
}

pub fn checkbox_style(
    p: &'static QwpPalette,
) -> impl Fn(&Theme, checkbox::Status) -> checkbox::Style {
    move |_, status| {
        let (is_checked, hovered, disabled) = match status {
            checkbox::Status::Active { is_checked } => (is_checked, false, false),
            checkbox::Status::Hovered { is_checked } => (is_checked, true, false),
            checkbox::Status::Disabled { is_checked } => (is_checked, false, true),
        };
        let (bg, border_color, icon_color) = if disabled {
            (
                if is_checked {
                    Color::from_rgba(p.primary.r, p.primary.g, p.primary.b, 0.40)
                } else {
                    p.log_panel_bg
                },
                p.input_border,
                p.text_muted,
            )
        } else if is_checked {
            (
                if hovered { p.primary_hover } else { p.primary },
                if hovered { p.primary_hover } else { p.primary },
                Color::WHITE,
            )
        } else {
            (
                p.input_bg,
                if hovered {
                    p.input_focus_border
                } else if p.is_dark {
                    Color::from_rgba(1.0, 1.0, 1.0, 0.25)
                } else {
                    color!(0x94a3b8)
                },
                p.text_secondary,
            )
        };
        checkbox::Style {
            background: Background::Color(bg),
            icon_color,
            border: Border {
                color: border_color,
                width: 1.0,
                radius: Radius::from(4.0),
            },
            text_color: Some(p.text_secondary),
        }
    }
}

pub fn rule_style(p: &'static QwpPalette) -> impl Fn(&Theme) -> rule::Style {
    move |_| rule::Style {
        color: p.separator,
        radius: Radius::from(0.0),
        fill_mode: rule::FillMode::Full,
        snap: true,
    }
}

pub fn splitter_rule_style(
    p: &'static QwpPalette,
    active: bool,
) -> impl Fn(&Theme) -> rule::Style {
    move |_| rule::Style {
        color: if active { p.primary } else { p.separator },
        radius: Radius::from(0.0),
        fill_mode: rule::FillMode::Full,
        snap: true,
    }
}

pub fn log_editor_style(
    p: &'static QwpPalette,
) -> impl Fn(&Theme, text_editor::Status) -> text_editor::Style {
    move |_, status| {
        let border_color = match status {
            text_editor::Status::Focused { .. } => p.input_focus_border,
            _ => p.card_border,
        };
        text_editor::Style {
            background: Background::Color(p.log_view_bg),
            border: Border {
                color: border_color,
                width: 1.0,
                radius: Radius::from(6.0),
            },
            placeholder: p.text_placeholder,
            value: p.log_view_text,
            selection: p.selection_bg,
        }
    }
}

pub fn scrollable_style(
    p: &'static QwpPalette,
) -> impl Fn(&Theme, scrollable::Status) -> scrollable::Style {
    move |_, status| {
        let thumb_color = match status {
            scrollable::Status::Hovered {
                is_horizontal_scrollbar_hovered: true,
                ..
            }
            | scrollable::Status::Hovered {
                is_vertical_scrollbar_hovered: true,
                ..
            }
            | scrollable::Status::Dragged { .. } => p.scrollbar_thumb_hover,
            _ => p.scrollbar_thumb,
        };
        let rail = scrollable::Rail {
            background: None,
            border: Border::default(),
            scroller: scrollable::Scroller {
                background: Background::Color(thumb_color),
                border: Border {
                    radius: Radius::from(999.0),
                    ..Default::default()
                },
            },
        };
        scrollable::Style {
            container: container::Style::default(),
            vertical_rail: rail,
            horizontal_rail: rail,
            gap: None,
            auto_scroll: scrollable::AutoScroll {
                background: Background::Color(p.popover_bg),
                border: Border {
                    color: p.popover_border,
                    width: 1.0,
                    radius: Radius::from(999.0),
                },
                shadow: Shadow::default(),
                icon: p.text_primary,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_palette_and_system_theme_resolution() {
        assert!(QwpPalette::for_mode(true).is_dark);
        assert!(!QwpPalette::for_mode(false).is_dark);

        assert!(resolve_is_dark(ThemeMode::Dark, theme::Mode::Light));
        assert!(!resolve_is_dark(ThemeMode::Light, theme::Mode::Dark));
        assert!(resolve_is_dark(ThemeMode::System, theme::Mode::Dark));
        assert!(!resolve_is_dark(ThemeMode::System, theme::Mode::Light));
        assert!(resolve_is_dark(ThemeMode::System, theme::Mode::None));

        let dark_theme = build_iced_theme(true);
        let light_theme = build_iced_theme(false);
        assert_eq!(dark_theme.palette().background, QwpPalette::DARK.root_bg);
        assert_eq!(light_theme.palette().background, QwpPalette::LIGHT.root_bg);
    }
}
