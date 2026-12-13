mod focusable;
mod icons;
mod modals;
mod state;
mod theme;
mod views;

use std::collections::{HashSet, VecDeque};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime};

use anyhow::Result;
use iced::futures::{SinkExt, Stream};
use iced::keyboard::{self, key::Named, Key};
use iced::widget::{
    button, column, container, operation, row, scrollable, space, text, text_editor, Id,
};
use iced::{
    clipboard, event, mouse, stream, system, time, window, Alignment, Element, Font, Length, Size,
    Subscription, Task, Theme,
};
use rust_i18n::t;
use tokio::io::{AsyncBufReadExt, BufReader};

use quic_waypipe_core::config::{default_config_dir, RemoteDevice, APP_NAME};
use quic_waypipe_core::control::{AudioMode, RemoteAppIcon, RemoteDesktopApp};
use quic_waypipe_core::diagnostics::{
    clear_app_diagnostic, clear_device_diagnostics, dismiss_app_diagnostic, AppDiagnosticsFile,
    AppVideoDiagnostic,
};
use quic_waypipe_core::error_log::{record_error_log_and_stderr, ErrorLogFile, ErrorLogLevel};
use quic_waypipe_core::profile::ProfilePreset;
use quic_waypipe_core::rpc::{fetch_active_sessions, fetch_remote_app_icon, fetch_remote_apps};
use crate::client_bin::{is_client_bin_available, resolve_client_bin};
use crate::desktop_install::{build_client_cli_args, default_local_applications_dir};
use crate::device_manager::{DeviceManager, SshAuth};
use crate::i18n::UiLanguage;
use crate::single_instance::{acquire_single_instance, InstanceAcquireOutcome};
use crate::ui_prefs::{GuiPreferences, LanguageMode, ThemeMode};

use state::{
    build_bench_cli_args, check_bench_device_config_warnings, clamp_pane_widths, clamped_step_index,
    local_time_hms, matches_app_filter, parse_important_client_log_line, AddDeviceForm,
    AppInstallFilter, AppLaunchFormState, BenchBufferMode, BenchLaunchForm, BenchLoadPattern,
    BenchOptions, BenchPacingMode, BenchResolution, ClientLogLevel, ConfirmRestartServerState,
    DeviceSettingsForm, LogStore, ModalState, RestartConfirmAction, SplitterKind, SshActionForm,
    SshDialogAction, DEFAULT_CENTER_WIDTH, DEFAULT_LEFT_WIDTH, ID_ABOUT_CLOSE_BTN, ID_ADD_DEV_NAME,
    ID_APP_LIST_ACTIVE, ID_APP_SCROLL, ID_BENCH_FPS, ID_DEV_SET_REMOTE_BIN, ID_DEVICE_LIST_ACTIVE,
    ID_DEVICE_SCROLL, ID_HEADER_MENU_BTN, ID_SSH_ACTION_PASSWORD,
};
use theme::QwpPalette;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientSpawnError {
    pub bin: String,
    pub not_found: bool,
    pub message: String,
}

#[derive(Clone)]
struct BootConfig {
    manager: DeviceManager,
    prefs: GuiPreferences,
    client_bin: PathBuf,
}

pub struct GuiApp {
    pub manager: DeviceManager,
    pub prefs: GuiPreferences,
    pub system_mode: iced::theme::Mode,
    pub selected_device_id: Option<String>,
    pub selected_app_id: Option<String>,
    pub app_search: String,
    pub installed_only: bool,
    pub app_form: Option<AppLaunchFormState>,
    pub client_bin: PathBuf,
    pub log_store: LogStore,
    pub log_editor_content: text_editor::Content,
    pub log_expanded: bool,
    pub status_text: String,
    pub status_is_error: bool,
    pub app_menu_open: bool,
    pub modal: ModalState,
    pub left_width: f32,
    pub center_width: f32,
    pub window_width: f32,
    pub dragging_splitter: Option<SplitterKind>,
    pub hovered_splitter: Option<SplitterKind>,
    pub diagnostics: AppDiagnosticsFile,
    pub diagnostics_mtime: Option<SystemTime>,
    pub last_seen_error_log_id: u64,
    pub error_log_mtime: Option<SystemTime>,
    pub active_streamed_client_pids: HashSet<u32>,
    pub in_flight_ssh_devices: HashSet<String>,
    pub bench_in_flight_devices: HashSet<String>,
    pub last_bench_options: Option<BenchOptions>,
    pub add_device_in_flight: bool,
}

#[derive(Debug, Clone)]
pub enum Message {
    // System & Window
    SystemThemeChanged(iced::theme::Mode),
    WindowResized(f32, f32),
    EscapePressed,
    TabPressed { shift: bool },
    SplitterDragStart(SplitterKind),
    SplitterDragMove(f32),
    SplitterDragEnd,
    SplitterHover(Option<SplitterKind>),

    // App Menu & Prefs
    ToggleAppMenu,
    CloseAppMenu,
    SetTheme(ThemeMode),
    SetLanguage(LanguageMode),
    OpenAboutModal,

    // Device & App Navigation
    SelectDevice(String),
    SelectPrevDevice,
    SelectNextDevice,
    SelectApp(String),
    SelectPrevApp,
    SelectNextApp,
    AppSearchChanged(String),
    InstalledOnlyToggled(bool),
    RefreshRemoteApps,
    RemoteAppsFetched {
        device_id: String,
        result: Result<Vec<RemoteDesktopApp>, String>,
    },

    // App Launch Form & Actions
    AppFormCompressChanged(String),
    AppFormVideoChanged(String),
    AppFormNoGpuToggled(bool),
    AppFormThreadsChanged(String),
    AppFormXwaylandToggled(bool),
    AppFormAudioChanged(AudioMode),
    AppFormAudioMicToggled(bool),
    AppFormAudioBitrateChanged(String),
    InstallOrSaveApp,
    AppIconFetchedForInstall {
        device_id: String,
        app: RemoteDesktopApp,
        opts: quic_waypipe_core::config::AppQuicOptions,
        icon: Result<Option<RemoteAppIcon>, String>,
    },
    UninstallApp,
    TestLaunchApp,
    TestLaunchStarted {
        pid: u32,
    },
    TestLaunchLog {
        app_name: String,
        level: ClientLogLevel,
        source: String,
        message: String,
    },
    TestLaunchFinished {
        pid: Option<u32>,
        app_name: String,
        result: Result<(bool, i32, String), ClientSpawnError>,
    },
    PollDiagnostics,
    ApplyNoGpuForSelectedApp,
    DismissVideoWarning,

    // Footer & Logs
    ToggleLogPanel,
    ClearLogs,
    LogEditorAction(text_editor::Action),
    CopyToClipboard(String),
    OpenUrl(String),
    OpenUrlFinished {
        url: String,
        result: Result<(), (bool, String)>,
    },

    // Bench Launch
    OpenLaunchBenchModal,
    BenchModeChanged(BenchBufferMode),
    BenchPatternChanged(BenchLoadPattern),
    BenchResolutionChanged(BenchResolution),
    BenchFpsChanged(String),
    BenchPacingChanged(BenchPacingMode),
    BenchDurationChanged(String),
    BenchStrictModeToggled(bool),
    BenchShowGraphToggled(bool),
    BenchShowHudControlsToggled(bool),
    BenchCompressChanged(String),
    BenchVideoChanged(String),
    BenchNoGpuToggled(bool),
    BenchThreadsChanged(String),
    SubmitLaunchBench,
    BenchStarted {
        pid: u32,
    },
    BenchLog {
        device_name: String,
        level: ClientLogLevel,
        source: String,
        message: String,
    },
    BenchFinished {
        pid: Option<u32>,
        device_id: String,
        device_name: String,
        result: Result<(bool, i32, String), ClientSpawnError>,
    },

    // Modals
    CloseModal,
    OpenAddDeviceModal,
    AddDeviceNameChanged(String),
    AddDeviceHostChanged(String),
    AddDeviceQuicPortChanged(String),
    AddDeviceSshUserChanged(String),
    AddDeviceSshPortChanged(String),
    AddDeviceSshPasswordChanged(String),
    AddDeviceRemoteBinChanged(String),
    SubmitAddDevice,
    AddDeviceFinished(Result<RemoteDevice, String>),

    OpenSshActionModal(SshDialogAction),
    SshActionPasswordChanged(String),
    SshActionForceLocalToggled(bool),
    SubmitSshAction,
    SshActionProbeFinished {
        action: RestartConfirmAction,
        device_id: String,
        device_name: String,
        auth: SshAuth,
        active_sessions: Option<(usize, Vec<String>)>,
    },
    ConfirmRestartServer,
    StartServerFinished {
        device_id: String,
        device_name: String,
        result: Result<(), String>,
    },
    ReissueCertsFinished {
        device_id: String,
        device_name: String,
        result: Result<(), String>,
    },
    RemoveDeviceFinished {
        device_id: String,
        device_name: String,
        result: Result<(), String>,
    },

    OpenDeviceSettingsModal(String),
    DevSettingsProfileChanged(ProfilePreset),
    DevSettingsBulkChanged(String),
    DevSettingsSingleStreamToggled(bool),
    DevSettingsCompressChanged(String),
    DevSettingsVideoChanged(String),
    DevSettingsNoGpuToggled(bool),
    DevSettingsThreadsChanged(String),
    DevSettingsXwaylandToggled(bool),
    DevSettingsAudioChanged(AudioMode),
    DevSettingsAudioMicToggled(bool),
    DevSettingsAudioBitrateChanged(String),
    DevSettingsRemoteBinChanged(String),
    SubmitDeviceSettings,
}

impl GuiApp {
    pub fn lang(&self) -> UiLanguage {
        self.prefs.language.resolve()
    }

    pub fn locale(&self) -> &'static str {
        self.lang().as_str()
    }

    pub fn is_dark(&self) -> bool {
        theme::resolve_is_dark(self.prefs.theme, self.system_mode)
    }

    pub fn palette(&self) -> &'static QwpPalette {
        QwpPalette::for_mode(self.is_dark())
    }

    pub fn selected_device(&self) -> Option<&RemoteDevice> {
        let id = self.selected_device_id.as_deref()?;
        self.manager.get_device(id)
    }

    pub fn selected_app(&self) -> Option<&RemoteDesktopApp> {
        let dev = self.selected_device()?;
        let app_id = self.selected_app_id.as_deref()?;
        dev.cached_remote_apps.iter().find(|a| a.id == app_id)
    }

    fn boot(cfg: BootConfig) -> (Self, Task<Message>) {
        let initial_device = cfg.manager.devices().first().map(|d| d.id.clone());
        let loc = cfg.prefs.language.resolve().as_str();
        let ready = t!("status.ready", locale = loc);
        let mut log_store = LogStore::new(200);
        log_store.push_info(&local_time_hms(), &ready);
        let mut log_editor_content = text_editor::Content::with_text(&log_store.render_text());
        log_editor_content.perform(text_editor::Action::Move(text_editor::Motion::DocumentEnd));

        let diagnostics = AppDiagnosticsFile::load_or_default(cfg.manager.config_dir());
        let diagnostics_mtime = AppDiagnosticsFile::file_mtime(cfg.manager.config_dir());
        let initial_error_log = ErrorLogFile::load_or_default(cfg.manager.config_dir());
        let last_seen_error_log_id = initial_error_log
            .entries
            .iter()
            .map(|e| e.id)
            .max()
            .unwrap_or(initial_error_log.next_id);
        let error_log_mtime = ErrorLogFile::file_mtime(cfg.manager.config_dir());

        let mut app = Self {
            manager: cfg.manager,
            prefs: cfg.prefs,
            system_mode: iced::theme::Mode::Dark,
            selected_device_id: initial_device,
            selected_app_id: None,
            app_search: String::new(),
            installed_only: false,
            app_form: None,
            client_bin: cfg.client_bin,
            log_store,
            log_editor_content,
            log_expanded: false,
            status_text: ready.into_owned(),
            status_is_error: false,
            app_menu_open: false,
            modal: ModalState::None,
            left_width: DEFAULT_LEFT_WIDTH,
            center_width: DEFAULT_CENTER_WIDTH,
            window_width: 1180.0,
            dragging_splitter: None,
            hovered_splitter: None,
            diagnostics,
            diagnostics_mtime,
            last_seen_error_log_id,
            error_log_mtime,
            active_streamed_client_pids: HashSet::new(),
            in_flight_ssh_devices: HashSet::new(),
            bench_in_flight_devices: HashSet::new(),
            last_bench_options: None,
            add_device_in_flight: false,
        };

        if !is_client_bin_available(&app.client_bin) {
            let bin_disp = app.client_bin.display().to_string();
            app.report_warn(
                &t!("error.client_bin_missing_on_boot_title", locale = loc),
                &t!(
                    "error.client_bin_missing_on_boot_body",
                    locale = loc,
                    bin = &bin_disp
                ),
            );
        }

        let mut tasks = vec![system::theme().map(Message::SystemThemeChanged)];
        if let Some(dev) = app.selected_device() {
            if dev.cached_remote_apps.is_empty() {
                tasks.push(app.spawn_fetch_remote_apps());
            }
        }
        (app, Task::batch(tasks))
    }

    fn reload_diagnostics_if_changed(&mut self) {
        let mtime = AppDiagnosticsFile::file_mtime(self.manager.config_dir());
        if mtime != self.diagnostics_mtime {
            self.diagnostics = AppDiagnosticsFile::load_or_default(self.manager.config_dir());
            self.diagnostics_mtime = mtime;
        }

        let err_mtime = ErrorLogFile::file_mtime(self.manager.config_dir());
        if err_mtime != self.error_log_mtime {
            self.error_log_mtime = err_mtime;
            let store = ErrorLogFile::load_or_default(self.manager.config_dir());
            let mut changed_log = false;
            for entry in store.entries {
                if entry.id <= self.last_seen_error_log_id {
                    continue;
                }
                self.last_seen_error_log_id = entry.id;
                if entry.component == "gui"
                    || self.active_streamed_client_pids.contains(&entry.pid)
                {
                    continue;
                }
                let ts = local_time_hms();
                let header = if entry.source.is_empty() {
                    entry.title.clone()
                } else if entry.title.is_empty() {
                    format!("[{}]", entry.source)
                } else {
                    format!("{} [{}]", entry.title, entry.source)
                };
                match entry.level {
                    ErrorLogLevel::Warn => {
                        self.log_store.push_warn(&ts, &header, &entry.message);
                        self.log_expanded = true;
                        self.status_is_error = false;
                        self.status_text = header;
                    }
                    ErrorLogLevel::Error => {
                        self.log_store.push_error(&ts, &header, &entry.message);
                        self.log_expanded = true;
                        self.status_is_error = true;
                        self.status_text = header;
                    }
                }
                changed_log = true;
            }
            if changed_log {
                self.sync_log_editor();
            }
        }
    }

    pub fn active_video_warning(
        &self,
        device_id: &str,
        app_id: &str,
    ) -> Option<&AppVideoDiagnostic> {
        let diag = self.diagnostics.get(device_id, app_id)?;
        if diag.dismissed {
            return None;
        }
        let dev = self.manager.get_device(device_id)?;
        let (no_gpu, video_opt) = if let Some(installed) = dev.installed_apps.get(app_id) {
            (
                installed.options.no_gpu,
                installed
                    .options
                    .video
                    .as_deref()
                    .or(dev.quic_options.video.as_deref()),
            )
        } else {
            (dev.quic_options.no_gpu, dev.quic_options.video.as_deref())
        };
        let video_disabled = video_opt
            .map(str::trim)
            .is_some_and(|v| v.eq_ignore_ascii_case("none"));
        if no_gpu || video_disabled {
            return None;
        }
        Some(diag)
    }

    fn sync_log_editor(&mut self) {
        let text = self.log_store.render_text();
        self.log_editor_content = text_editor::Content::with_text(&text);
        self.log_editor_content
            .perform(text_editor::Action::Move(text_editor::Motion::DocumentEnd));
    }

    fn set_status(&mut self, msg: &str) {
        let ts = local_time_hms();
        self.log_store.push_info(&ts, msg);
        self.status_is_error = false;
        self.status_text = msg.to_string();
        self.sync_log_editor();
    }

    fn report_warn(&mut self, title: &str, detail: &str) {
        let ts = local_time_hms();
        self.log_store.push_warn(&ts, title, detail);
        self.log_expanded = true;
        self.status_is_error = false;
        self.status_text = title.to_string();
        self.sync_log_editor();
        let cfg_dir = self.manager.config_dir().to_path_buf();
        if let Some(entry) = record_error_log_and_stderr(
            &cfg_dir,
            ErrorLogLevel::Warn,
            "gui",
            "ui",
            title,
            detail,
            self.selected_device_id.as_deref(),
            self.selected_app_id.as_deref(),
        ) {
            self.last_seen_error_log_id = self.last_seen_error_log_id.max(entry.id);
            self.error_log_mtime = ErrorLogFile::file_mtime(&cfg_dir);
        }
        spawn_gui_warn_notification(title, detail);
    }

    fn report_error(&mut self, title: &str, detail: &str) {
        let ts = local_time_hms();
        self.log_store.push_error(&ts, title, detail);
        self.log_expanded = true;
        self.status_is_error = true;
        self.status_text = title.to_string();
        self.sync_log_editor();
        let cfg_dir = self.manager.config_dir().to_path_buf();
        if let Some(entry) = record_error_log_and_stderr(
            &cfg_dir,
            ErrorLogLevel::Error,
            "gui",
            "ui",
            title,
            detail,
            self.selected_device_id.as_deref(),
            self.selected_app_id.as_deref(),
        ) {
            self.last_seen_error_log_id = self.last_seen_error_log_id.max(entry.id);
            self.error_log_mtime = ErrorLogFile::file_mtime(&cfg_dir);
        }
    }

    fn sync_app_form(&mut self) {
        let form = match (self.selected_device(), self.selected_app_id.as_deref()) {
            (Some(dev), Some(app_id))
                if dev.cached_remote_apps.iter().any(|a| a.id == app_id) =>
            {
                Some(AppLaunchFormState::from_device_and_app(dev, app_id))
            }
            _ => None,
        };
        if form.is_none() {
            self.selected_app_id = None;
        }
        self.app_form = form;
    }

    fn step_device_selection(&mut self, prev: bool) -> Task<Message> {
        let devices = self.manager.devices();
        let current = self
            .selected_device_id
            .as_deref()
            .and_then(|id| devices.iter().position(|d| d.id == id));
        let Some(next_idx) = clamped_step_index(devices.len(), current, prev) else {
            return Task::none();
        };
        let len = devices.len();
        let next_id = devices[next_idx].id.clone();
        let changed = self.selected_device_id.as_deref() != Some(next_id.as_str());
        if changed {
            self.selected_device_id = Some(next_id);
            self.selected_app_id = None;
            self.app_form = None;
        }
        let mut tasks = vec![operation::focus(Id::new(ID_DEVICE_LIST_ACTIVE))];
        if len > 1 {
            let y = next_idx as f32 / (len - 1) as f32;
            tasks.push(operation::snap_to(
                Id::new(ID_DEVICE_SCROLL),
                operation::RelativeOffset {
                    x: None,
                    y: Some(y),
                },
            ));
        }
        if changed
            && self
                .selected_device()
                .is_some_and(|d| d.cached_remote_apps.is_empty())
        {
            tasks.push(self.spawn_fetch_remote_apps());
        }
        Task::batch(tasks)
    }

    fn step_app_selection(&mut self, prev: bool) -> Task<Message> {
        let filter = if self.installed_only {
            AppInstallFilter::InstalledOnly
        } else {
            AppInstallFilter::All
        };
        let Some(dev) = self.selected_device() else {
            return Task::none();
        };
        let filtered_ids: Vec<String> = dev
            .cached_remote_apps
            .iter()
            .filter(|a| {
                matches_app_filter(
                    a,
                    dev.installed_apps.contains_key(&a.id),
                    &self.app_search,
                    filter,
                )
            })
            .map(|a| a.id.clone())
            .collect();
        let current = self
            .selected_app_id
            .as_deref()
            .and_then(|id| filtered_ids.iter().position(|aid| aid == id));
        let Some(next_idx) = clamped_step_index(filtered_ids.len(), current, prev) else {
            return Task::none();
        };
        let len = filtered_ids.len();
        self.selected_app_id = Some(filtered_ids[next_idx].clone());
        self.sync_app_form();
        let mut tasks = vec![operation::focus(Id::new(ID_APP_LIST_ACTIVE))];
        if len > 1 {
            let y = next_idx as f32 / (len - 1) as f32;
            tasks.push(operation::snap_to(
                Id::new(ID_APP_SCROLL),
                operation::RelativeOffset {
                    x: None,
                    y: Some(y),
                },
            ));
        }
        Task::batch(tasks)
    }

    fn spawn_fetch_remote_apps(&mut self) -> Task<Message> {
        let Some(dev) = self.selected_device().cloned() else {
            return Task::none();
        };
        let loc = self.locale();
        self.set_status(&t!(
            "status.fetching_apps",
            locale = loc,
            device_name = &dev.name
        ));
        let device_id = dev.id.clone();

        Task::perform(
            async move {
                let connect = dev.connect_addr().map_err(|e| format!("{e:#}"))?;
                fetch_remote_apps(
                    connect,
                    &dev.server_name,
                    &dev.client_cert_path(),
                    &dev.client_key_path(),
                    &dev.server_ca_path(),
                )
                .await
                .map_err(|e| format!("{e:#}"))
            },
            move |result| Message::RemoteAppsFetched { device_id, result },
        )
    }

    fn theme(&self) -> Theme {
        theme::build_iced_theme(self.is_dark())
    }

    fn subscription(&self) -> Subscription<Message> {
        let theme_sub = system::theme_changes().map(Message::SystemThemeChanged);
        let events_sub = event::listen_with(|evt, _status, _window_id| match evt {
            iced::Event::Window(window::Event::Resized(size)) => {
                Some(Message::WindowResized(size.width, size.height))
            }
            iced::Event::Window(window::Event::Focused) => Some(Message::PollDiagnostics),
            iced::Event::Keyboard(keyboard::Event::KeyPressed {
                key: Key::Named(Named::Escape),
                ..
            }) => Some(Message::EscapePressed),
            iced::Event::Keyboard(keyboard::Event::KeyPressed {
                key: Key::Named(Named::Tab),
                modifiers,
                ..
            }) if !modifiers.control() && !modifiers.alt() && !modifiers.logo() => {
                Some(Message::TabPressed {
                    shift: modifiers.shift(),
                })
            }
            iced::Event::Mouse(mouse::Event::CursorMoved { position }) => {
                Some(Message::SplitterDragMove(position.x))
            }
            iced::Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)) => {
                Some(Message::SplitterDragEnd)
            }
            _ => None,
        });
        let diag_poll_sub = time::every(Duration::from_secs(3)).map(|_| Message::PollDiagnostics);
        Subscription::batch([theme_sub, events_sub, diag_poll_sub])
    }

    fn update(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::SystemThemeChanged(mode) => {
                self.system_mode = mode;
                Task::none()
            }
            Message::WindowResized(width, _height) => {
                self.window_width = width;
                let (l, c) = clamp_pane_widths(self.left_width, self.center_width, width);
                self.left_width = l;
                self.center_width = c;
                Task::none()
            }
            Message::EscapePressed => {
                if self.app_menu_open {
                    self.app_menu_open = false;
                    return operation::focus(Id::new(ID_HEADER_MENU_BTN));
                } else if !matches!(self.modal, ModalState::None) {
                    self.close_active_modal();
                }
                Task::none()
            }
            Message::TabPressed { shift } => {
                if shift {
                    operation::focus_previous()
                } else {
                    operation::focus_next()
                }
            }
            Message::SplitterDragStart(kind) => {
                self.dragging_splitter = Some(kind);
                Task::none()
            }
            Message::SplitterDragMove(x) => {
                let Some(kind) = self.dragging_splitter else {
                    return Task::none();
                };
                match kind {
                    SplitterKind::Left => {
                        let (l, c) = clamp_pane_widths(x, self.center_width, self.window_width);
                        self.left_width = l;
                        self.center_width = c;
                    }
                    SplitterKind::Center => {
                        let desired_center = x - self.left_width - 5.0;
                        let (l, c) =
                            clamp_pane_widths(self.left_width, desired_center, self.window_width);
                        self.left_width = l;
                        self.center_width = c;
                    }
                }
                Task::none()
            }
            Message::SplitterDragEnd => {
                self.dragging_splitter = None;
                Task::none()
            }
            Message::SplitterHover(hovered) => {
                self.hovered_splitter = hovered;
                Task::none()
            }

            Message::ToggleAppMenu => {
                self.app_menu_open = !self.app_menu_open;
                if self.app_menu_open {
                    operation::focus_next()
                } else {
                    operation::focus(Id::new(ID_HEADER_MENU_BTN))
                }
            }
            Message::CloseAppMenu => {
                self.app_menu_open = false;
                operation::focus(Id::new(ID_HEADER_MENU_BTN))
            }
            Message::SetTheme(mode) => {
                self.app_menu_open = false;
                self.prefs.theme = mode;
                if let Err(err) = self.prefs.save(self.manager.config_dir()) {
                    let loc = self.locale();
                    self.report_error(&t!("error.save_ui_prefs", locale = loc), &format!("{err:#}"));
                }
                Task::none()
            }
            Message::SetLanguage(lang_mode) => {
                self.app_menu_open = false;
                self.prefs.language = lang_mode;
                let loc = self.locale();
                if !self.status_is_error {
                    let is_initial_ready = self.status_text.is_empty()
                        || self.status_text
                            == t!("status.ready", locale = UiLanguage::Ja.as_str()).as_ref()
                        || self.status_text
                            == t!("status.ready", locale = UiLanguage::En.as_str()).as_ref();
                    if is_initial_ready {
                        self.status_text = t!("status.ready", locale = loc).into_owned();
                    }
                }
                if let Err(err) = self.prefs.save(self.manager.config_dir()) {
                    self.report_error(&t!("error.save_ui_prefs", locale = loc), &format!("{err:#}"));
                }
                Task::none()
            }
            Message::OpenAboutModal => {
                self.app_menu_open = false;
                self.modal = ModalState::About;
                operation::focus(Id::new(ID_ABOUT_CLOSE_BTN))
            }

            Message::SelectDevice(id) => {
                let focus_task = operation::focus(Id::new(ID_DEVICE_LIST_ACTIVE));
                self.reload_diagnostics_if_changed();
                if self.selected_device_id.as_deref() == Some(id.as_str()) {
                    return focus_task;
                }
                self.selected_device_id = Some(id);
                self.selected_app_id = None;
                self.app_form = None;
                let should_fetch = self
                    .selected_device()
                    .is_some_and(|d| d.cached_remote_apps.is_empty());
                if should_fetch {
                    Task::batch([self.spawn_fetch_remote_apps(), focus_task])
                } else {
                    focus_task
                }
            }
            Message::SelectPrevDevice => self.step_device_selection(true),
            Message::SelectNextDevice => self.step_device_selection(false),
            Message::SelectApp(app_id) => {
                self.selected_app_id = Some(app_id);
                self.sync_app_form();
                operation::focus(Id::new(ID_APP_LIST_ACTIVE))
            }
            Message::SelectPrevApp => self.step_app_selection(true),
            Message::SelectNextApp => self.step_app_selection(false),
            Message::AppSearchChanged(query) => {
                self.app_search = query;
                Task::none()
            }
            Message::InstalledOnlyToggled(val) => {
                self.installed_only = val;
                Task::none()
            }
            Message::RefreshRemoteApps => {
                self.reload_diagnostics_if_changed();
                self.spawn_fetch_remote_apps()
            }
            Message::RemoteAppsFetched { device_id, result } => {
                let loc = self.locale();
                match result {
                    Ok(apps) => {
                        let count = apps.len();
                        let save_res = self.manager.set_cached_remote_apps(&device_id, apps);
                        self.sync_app_form();
                        match save_res {
                            Ok(()) => {
                                self.set_status(&t!("status.fetched_apps", locale = loc, count = count))
                            }
                            Err(err) => self.report_error(
                                &t!("error.save_config", locale = loc),
                                &format!("{err:#}"),
                            ),
                        }
                    }
                    Err(err) => {
                        self.report_error(&t!("error.fetch_apps", locale = loc), &err);
                    }
                }
                Task::none()
            }

            Message::AppFormCompressChanged(val) => {
                if let Some(ref mut f) = self.app_form {
                    f.compress = val;
                }
                Task::none()
            }
            Message::AppFormVideoChanged(val) => {
                if let Some(ref mut f) = self.app_form {
                    f.video = val;
                }
                Task::none()
            }
            Message::AppFormNoGpuToggled(val) => {
                if let Some(ref mut f) = self.app_form {
                    f.no_gpu = val;
                }
                Task::none()
            }
            Message::AppFormThreadsChanged(val) => {
                if let Some(ref mut f) = self.app_form {
                    f.threads = val;
                }
                Task::none()
            }
            Message::AppFormXwaylandToggled(val) => {
                if let Some(ref mut f) = self.app_form {
                    f.xwayland = val;
                }
                Task::none()
            }
            Message::AppFormAudioChanged(mode) => {
                if let Some(ref mut f) = self.app_form {
                    f.audio = mode;
                }
                Task::none()
            }
            Message::AppFormAudioMicToggled(val) => {
                if let Some(ref mut f) = self.app_form {
                    f.audio_mic = val;
                }
                Task::none()
            }
            Message::AppFormAudioBitrateChanged(val) => {
                if let Some(ref mut f) = self.app_form {
                    f.audio_bitrate_kbps = val;
                }
                Task::none()
            }
            Message::InstallOrSaveApp => {
                let loc = self.locale();
                let Some(ref form) = self.app_form else {
                    return Task::none();
                };
                let (Some(dev), Some(app)) = (
                    self.selected_device().cloned(),
                    self.selected_app().cloned(),
                ) else {
                    return Task::none();
                };
                let opts = match form.to_options(loc) {
                    Ok(o) => o,
                    Err(msg) => {
                        self.report_error(&t!("error.app_options_input", locale = loc), &msg);
                        return Task::none();
                    }
                };
                self.set_status(&t!("status.installing_app", locale = loc, name = &app.name));
                let dev_id = dev.id.clone();
                let has_icon = app.icon.is_some();
                let app_id = app.id.clone();

                Task::perform(
                    async move {
                        if !has_icon {
                            return Ok(None);
                        }
                        let connect = dev.connect_addr().map_err(|e| format!("{e:#}"))?;
                        match tokio::time::timeout(
                            Duration::from_secs(5),
                            fetch_remote_app_icon(
                                connect,
                                &dev.server_name,
                                &dev.client_cert_path(),
                                &dev.client_key_path(),
                                &dev.server_ca_path(),
                                &app_id,
                            ),
                        )
                        .await
                        {
                            Ok(Ok(icon)) => Ok(icon),
                            Ok(Err(err)) => Err(format!("{err:#}")),
                            Err(_) => Err("timed out after 5s fetching remote app icon".to_string()),
                        }
                    },
                    move |icon| Message::AppIconFetchedForInstall {
                        device_id: dev_id,
                        app,
                        opts,
                        icon,
                    },
                )
            }
            Message::AppIconFetchedForInstall {
                device_id,
                app,
                opts,
                icon,
            } => {
                let loc = self.locale();
                let bin = self.client_bin.clone();
                let resolved_icon = match icon {
                    Ok(ic) => ic,
                    Err(err_msg) => {
                        self.report_warn(
                            &t!("error.icon_fetch_warn", locale = loc, name = &app.name),
                            &err_msg,
                        );
                        None
                    }
                };
                let prev_opts = self
                    .manager
                    .get_device(&device_id)
                    .and_then(|d| d.installed_apps.get(&app.id))
                    .map(|c| (c.options.no_gpu, c.options.video.clone()));
                let should_clear_diag = opts.no_gpu
                    || opts
                        .video
                        .as_deref()
                        .map(str::trim)
                        .is_some_and(|v| v.eq_ignore_ascii_case("none"))
                    || prev_opts.is_some_and(|(prev_no_gpu, prev_video)| {
                        prev_no_gpu != opts.no_gpu || prev_video != opts.video
                    });
                match self.manager.install_app(
                    &device_id,
                    &app,
                    opts,
                    &bin,
                    resolved_icon.as_ref(),
                ) {
                    Ok(desktop_path) => {
                        if should_clear_diag {
                            match clear_app_diagnostic(
                                self.manager.config_dir(),
                                &device_id,
                                &app.id,
                            ) {
                                Ok(updated) => {
                                    self.diagnostics = updated;
                                    self.diagnostics_mtime =
                                        AppDiagnosticsFile::file_mtime(self.manager.config_dir());
                                }
                                Err(err) => {
                                    tracing::warn!(error = %err, device_id = %device_id, app_id = %app.id, "failed clearing app diagnostics");
                                }
                            }
                        }
                        self.sync_app_form();
                        let icon_linked = self
                            .manager
                            .get_device(&device_id)
                            .and_then(|d| d.installed_apps.get(&app.id))
                            .and_then(|c| c.icon_file.as_ref())
                            .is_some();
                        let path_str = desktop_path.display().to_string();
                        let msg = if icon_linked {
                            t!(
                                "status.saved_app_with_icon",
                                locale = loc,
                                name = &app.name,
                                path = &path_str
                            )
                        } else {
                            t!(
                                "status.saved_app",
                                locale = loc,
                                name = &app.name,
                                path = &path_str
                            )
                        };
                        self.set_status(&msg);
                    }
                    Err(err) => {
                        self.report_error(
                            &t!("error.install_app", locale = loc),
                            &format!("{err:#}"),
                        );
                    }
                }
                Task::none()
            }
            Message::UninstallApp => {
                let loc = self.locale();
                let (Some(dev_id), Some(app_id)) =
                    (self.selected_device_id.clone(), self.selected_app_id.clone())
                else {
                    return Task::none();
                };
                match self.manager.uninstall_app(&dev_id, &app_id) {
                    Ok(()) => {
                        match clear_app_diagnostic(self.manager.config_dir(), &dev_id, &app_id) {
                            Ok(updated) => {
                                self.diagnostics = updated;
                                self.diagnostics_mtime =
                                    AppDiagnosticsFile::file_mtime(self.manager.config_dir());
                            }
                            Err(err) => {
                                tracing::warn!(error = %err, device_id = %dev_id, app_id = %app_id, "failed clearing app diagnostics on uninstall");
                            }
                        }
                        self.sync_app_form();
                        self.set_status(&t!("status.uninstalled_app", locale = loc));
                    }
                    Err(err) => {
                        self.report_error(
                            &t!("error.uninstall_app", locale = loc),
                            &format!("{err:#}"),
                        );
                    }
                }
                Task::none()
            }
            Message::TestLaunchApp => {
                let loc = self.locale();
                let Some(ref form) = self.app_form else {
                    return Task::none();
                };
                let (Some(dev), Some(app)) = (
                    self.selected_device().cloned(),
                    self.selected_app().cloned(),
                ) else {
                    return Task::none();
                };
                let opts = match form.to_options(loc) {
                    Ok(o) => o,
                    Err(msg) => {
                        self.report_error(&t!("error.app_options_input", locale = loc), &msg);
                        return Task::none();
                    }
                };
                let bin = self.client_bin.clone();
                let cfg_override = self
                    .manager
                    .config_dir_override_for_desktop()
                    .map(Path::to_path_buf);
                let args = build_client_cli_args(
                    &dev.id,
                    Some(app.id.as_str()),
                    cfg_override.as_deref(),
                    &opts,
                    &app.command_args,
                );
                let app_name = app.name.clone();
                self.set_status(&t!("status.launching_app", locale = loc, name = &app_name));

                let app_name_stream = app_name.clone();
                Task::stream(run_client_streaming(bin, args, move |evt| match evt {
                    ClientStreamEvent::Started(pid) => Message::TestLaunchStarted { pid },
                    ClientStreamEvent::Log {
                        level,
                        source,
                        message,
                    } => Message::TestLaunchLog {
                        app_name: app_name_stream.clone(),
                        level,
                        source,
                        message,
                    },
                    ClientStreamEvent::Finished { pid, result } => Message::TestLaunchFinished {
                        pid,
                        app_name: app_name_stream.clone(),
                        result,
                    },
                }))
            }
            Message::TestLaunchStarted { pid } => {
                self.active_streamed_client_pids.insert(pid);
                Task::none()
            }
            Message::TestLaunchLog {
                app_name,
                level,
                source,
                message,
            } => {
                let loc = self.locale();
                let title = t!(
                    "error.app_log_title",
                    locale = loc,
                    name = &app_name,
                    source = &source
                );
                match level {
                    ClientLogLevel::Error => self.report_error(&title, &message),
                    ClientLogLevel::Warn => self.report_warn(&title, &message),
                }
                Task::none()
            }
            Message::TestLaunchFinished {
                pid,
                app_name,
                result,
            } => {
                let loc = self.locale();
                if let Some(p) = pid {
                    self.active_streamed_client_pids.remove(&p);
                }
                self.reload_diagnostics_if_changed();
                match result {
                    Ok((true, _, _)) => {
                        self.set_status(&t!("status.exited_app", locale = loc, name = &app_name));
                    }
                    Ok((false, code, detail)) => {
                        let msg = if detail.is_empty() {
                            t!("error.process_exited_code", locale = loc, code = code).into_owned()
                        } else {
                            detail
                        };
                        self.report_error(
                            &t!("error.app_launch_title", locale = loc, code = code),
                            &msg,
                        );
                    }
                    Err(spawn_err) => {
                        let detail = if spawn_err.not_found {
                            t!(
                                "error.client_bin_not_found",
                                locale = loc,
                                bin = &spawn_err.bin
                            )
                            .into_owned()
                        } else {
                            t!(
                                "error.client_spawn_failed",
                                locale = loc,
                                bin = &spawn_err.bin,
                                err = &spawn_err.message
                            )
                            .into_owned()
                        };
                        self.report_error(&t!("error.client_launch", locale = loc), &detail);
                    }
                }
                Task::none()
            }
            Message::PollDiagnostics => {
                self.reload_diagnostics_if_changed();
                Task::none()
            }
            Message::ApplyNoGpuForSelectedApp => {
                let loc = self.locale();
                let (Some(dev), Some(app)) = (
                    self.selected_device().cloned(),
                    self.selected_app().cloned(),
                ) else {
                    return Task::none();
                };
                if let Some(ref mut form) = self.app_form {
                    form.no_gpu = true;
                }
                let is_installed = dev.installed_apps.contains_key(&app.id);
                if !is_installed {
                    self.set_status(&t!("status.applied_no_gpu_to_form", locale = loc));
                    return Task::none();
                }
                let Some(ref form) = self.app_form else {
                    return Task::none();
                };
                let opts = match form.to_options(loc) {
                    Ok(o) => o,
                    Err(msg) => {
                        self.report_error(&t!("error.app_options_input", locale = loc), &msg);
                        return Task::none();
                    }
                };
                let bin = self.client_bin.clone();
                match self.manager.install_app(&dev.id, &app, opts, &bin, None) {
                    Ok(desktop_path) => {
                        match clear_app_diagnostic(self.manager.config_dir(), &dev.id, &app.id) {
                            Ok(updated) => {
                                self.diagnostics = updated;
                                self.diagnostics_mtime =
                                    AppDiagnosticsFile::file_mtime(self.manager.config_dir());
                            }
                            Err(err) => {
                                tracing::warn!(error = %err, device_id = %dev.id, app_id = %app.id, "failed clearing app diagnostics after applying --no-gpu");
                            }
                        }
                        self.sync_app_form();
                        let path_str = desktop_path.display().to_string();
                        self.set_status(&t!(
                            "status.saved_app",
                            locale = loc,
                            name = &app.name,
                            path = &path_str
                        ));
                    }
                    Err(err) => {
                        self.report_error(
                            &t!("error.install_app", locale = loc),
                            &format!("{err:#}"),
                        );
                    }
                }
                Task::none()
            }
            Message::DismissVideoWarning => {
                let loc = self.locale();
                let (Some(dev), Some(app)) = (self.selected_device(), self.selected_app()) else {
                    return Task::none();
                };
                let dev_id = dev.id.clone();
                let app_id = app.id.clone();
                let app_name = app.name.clone();
                match dismiss_app_diagnostic(self.manager.config_dir(), &dev_id, &app_id) {
                    Ok(updated) => {
                        self.diagnostics = updated;
                        self.diagnostics_mtime =
                            AppDiagnosticsFile::file_mtime(self.manager.config_dir());
                        self.set_status(&t!(
                            "status.dismissed_video_warning",
                            locale = loc,
                            name = &app_name
                        ));
                    }
                    Err(err) => {
                        self.report_error(
                            &t!("error.save_diagnostics", locale = loc),
                            &format!("{err:#}"),
                        );
                    }
                }
                Task::none()
            }

            Message::ToggleLogPanel => {
                self.log_expanded = !self.log_expanded;
                Task::none()
            }
            Message::ClearLogs => {
                self.log_store.clear();
                self.status_is_error = false;
                self.sync_log_editor();
                Task::none()
            }
            Message::OpenLaunchBenchModal => {
                self.app_menu_open = false;
                let Some(dev) = self.selected_device() else {
                    return Task::none();
                };
                if self.bench_in_flight_devices.contains(&dev.id) {
                    return Task::none();
                }
                self.modal = ModalState::LaunchBench(BenchLaunchForm::from_device(
                    dev,
                    self.last_bench_options.as_ref(),
                ));
                operation::focus(Id::new(ID_BENCH_FPS))
            }
            Message::BenchModeChanged(v) => {
                if let ModalState::LaunchBench(ref mut f) = self.modal {
                    f.mode = v;
                }
                Task::none()
            }
            Message::BenchPatternChanged(v) => {
                if let ModalState::LaunchBench(ref mut f) = self.modal {
                    f.pattern = v;
                }
                Task::none()
            }
            Message::BenchResolutionChanged(v) => {
                if let ModalState::LaunchBench(ref mut f) = self.modal {
                    f.resolution = v;
                }
                Task::none()
            }
            Message::BenchFpsChanged(v) => {
                if let ModalState::LaunchBench(ref mut f) = self.modal {
                    f.fps = v;
                }
                Task::none()
            }
            Message::BenchPacingChanged(v) => {
                if let ModalState::LaunchBench(ref mut f) = self.modal {
                    f.pacing = v;
                }
                Task::none()
            }
            Message::BenchDurationChanged(v) => {
                if let ModalState::LaunchBench(ref mut f) = self.modal {
                    f.duration_secs = v;
                }
                Task::none()
            }
            Message::BenchStrictModeToggled(v) => {
                if let ModalState::LaunchBench(ref mut f) = self.modal {
                    f.strict_mode = v;
                }
                Task::none()
            }
            Message::BenchShowGraphToggled(v) => {
                if let ModalState::LaunchBench(ref mut f) = self.modal {
                    f.show_graph = v;
                }
                Task::none()
            }
            Message::BenchShowHudControlsToggled(v) => {
                if let ModalState::LaunchBench(ref mut f) = self.modal {
                    f.show_hud_controls = v;
                }
                Task::none()
            }
            Message::BenchCompressChanged(v) => {
                if let ModalState::LaunchBench(ref mut f) = self.modal {
                    f.compress = v;
                }
                Task::none()
            }
            Message::BenchVideoChanged(v) => {
                if let ModalState::LaunchBench(ref mut f) = self.modal {
                    f.video = v;
                }
                Task::none()
            }
            Message::BenchNoGpuToggled(v) => {
                if let ModalState::LaunchBench(ref mut f) = self.modal {
                    f.no_gpu = v;
                }
                Task::none()
            }
            Message::BenchThreadsChanged(v) => {
                if let ModalState::LaunchBench(ref mut f) = self.modal {
                    f.threads = v;
                }
                Task::none()
            }
            Message::SubmitLaunchBench => {
                let loc = self.locale();
                let ModalState::LaunchBench(ref mut form) = self.modal else {
                    return Task::none();
                };
                let dev_id = form.device_id.clone();
                if self.bench_in_flight_devices.contains(&dev_id) {
                    self.modal = ModalState::None;
                    return Task::none();
                }
                let req = match form.validate(loc) {
                    Ok(r) => r,
                    Err(msg) => {
                        form.error = Some(msg.clone());
                        self.report_error(&t!("error.bench_options_input", locale = loc), &msg);
                        return Task::none();
                    }
                };
                let Some(dev) = self.manager.get_device(&dev_id).cloned() else {
                    self.modal = ModalState::None;
                    return Task::none();
                };
                self.last_bench_options = Some(req.bench.clone());
                self.modal = ModalState::None;

                let config_warnings = check_bench_device_config_warnings(&dev, &req, loc);
                for warn_msg in &config_warnings {
                    self.report_warn(
                        &t!("error.bench_config_warning", locale = loc, name = &dev.name),
                        warn_msg,
                    );
                }

                let bin = self.client_bin.clone();
                let cfg_override = self
                    .manager
                    .config_dir_override_for_desktop()
                    .map(Path::to_path_buf);
                let args = build_bench_cli_args(&dev.id, cfg_override.as_deref(), &req);
                let dev_name = dev.name.clone();

                self.bench_in_flight_devices.insert(dev_id.clone());
                if config_warnings.is_empty() {
                    self.set_status(&t!("status.launching_bench", locale = loc, name = &dev_name));
                }

                Task::stream(run_client_streaming(bin, args, move |evt| match evt {
                    ClientStreamEvent::Started(pid) => Message::BenchStarted { pid },
                    ClientStreamEvent::Log {
                        level,
                        source,
                        message,
                    } => Message::BenchLog {
                        device_name: dev_name.clone(),
                        level,
                        source,
                        message,
                    },
                    ClientStreamEvent::Finished { pid, result } => Message::BenchFinished {
                        pid,
                        device_id: dev_id.clone(),
                        device_name: dev_name.clone(),
                        result,
                    },
                }))
            }
            Message::BenchStarted { pid } => {
                self.active_streamed_client_pids.insert(pid);
                Task::none()
            }
            Message::BenchLog {
                device_name,
                level,
                source,
                message,
            } => {
                let loc = self.locale();
                let title = t!(
                    "error.bench_log_title",
                    locale = loc,
                    name = &device_name,
                    source = &source
                );
                match level {
                    ClientLogLevel::Error => self.report_error(&title, &message),
                    ClientLogLevel::Warn => self.report_warn(&title, &message),
                }
                Task::none()
            }
            Message::BenchFinished {
                pid,
                device_id,
                device_name,
                result,
            } => {
                let loc = self.locale();
                if let Some(p) = pid {
                    self.active_streamed_client_pids.remove(&p);
                }
                self.bench_in_flight_devices.remove(&device_id);
                match result {
                    Ok((true, _, _)) => {
                        self.set_status(&t!("status.exited_bench", locale = loc, name = &device_name));
                    }
                    Ok((false, code, detail)) => {
                        let msg = if detail.is_empty() {
                            t!("error.process_exited_code", locale = loc, code = code).into_owned()
                        } else {
                            detail
                        };
                        self.report_error(
                            &t!("error.bench_launch_title", locale = loc, code = code),
                            &msg,
                        );
                    }
                    Err(spawn_err) => {
                        let detail = if spawn_err.not_found {
                            t!(
                                "error.client_bin_not_found",
                                locale = loc,
                                bin = &spawn_err.bin
                            )
                            .into_owned()
                        } else {
                            t!(
                                "error.client_spawn_failed",
                                locale = loc,
                                bin = &spawn_err.bin,
                                err = &spawn_err.message
                            )
                            .into_owned()
                        };
                        self.report_error(&t!("error.client_launch", locale = loc), &detail);
                    }
                }
                Task::none()
            }
            Message::LogEditorAction(action) => {
                if !action.is_edit() {
                    self.log_editor_content.perform(action);
                }
                Task::none()
            }
            Message::CopyToClipboard(content) => {
                let loc = self.locale();
                self.set_status(&t!("status.copied", locale = loc));
                clipboard::write(content)
            }
            Message::OpenUrl(url) => {
                let url_done = url.clone();
                Task::perform(open_url_command(url), move |result| {
                    Message::OpenUrlFinished {
                        url: url_done,
                        result,
                    }
                })
            }
            Message::OpenUrlFinished { url, result } => {
                if let Err((not_found, err_msg)) = result {
                    let loc = self.locale();
                    let detail = if not_found {
                        t!("error.xdg_open_not_found", locale = loc, url = &url).into_owned()
                    } else {
                        err_msg
                    };
                    self.report_error(&t!("error.open_url", locale = loc), &detail);
                }
                Task::none()
            }

            Message::CloseModal => {
                self.close_active_modal();
                Task::none()
            }
            Message::OpenAddDeviceModal => {
                self.app_menu_open = false;
                self.modal = ModalState::AddDevice(AddDeviceForm::default());
                operation::focus(Id::new(ID_ADD_DEV_NAME))
            }
            Message::AddDeviceNameChanged(v) => {
                if let ModalState::AddDevice(ref mut f) = self.modal {
                    f.name = v;
                }
                Task::none()
            }
            Message::AddDeviceHostChanged(v) => {
                if let ModalState::AddDevice(ref mut f) = self.modal {
                    f.host = v;
                }
                Task::none()
            }
            Message::AddDeviceQuicPortChanged(v) => {
                if let ModalState::AddDevice(ref mut f) = self.modal {
                    f.quic_port = v;
                }
                Task::none()
            }
            Message::AddDeviceSshUserChanged(v) => {
                if let ModalState::AddDevice(ref mut f) = self.modal {
                    f.ssh_user = v;
                }
                Task::none()
            }
            Message::AddDeviceSshPortChanged(v) => {
                if let ModalState::AddDevice(ref mut f) = self.modal {
                    f.ssh_port = v;
                }
                Task::none()
            }
            Message::AddDeviceSshPasswordChanged(v) => {
                if let ModalState::AddDevice(ref mut f) = self.modal {
                    f.ssh_password = v;
                }
                Task::none()
            }
            Message::AddDeviceRemoteBinChanged(v) => {
                if let ModalState::AddDevice(ref mut f) = self.modal {
                    f.remote_bin = v;
                }
                Task::none()
            }
            Message::SubmitAddDevice => {
                let loc = self.locale();
                if self.add_device_in_flight {
                    return Task::none();
                }
                let ModalState::AddDevice(ref mut form) = self.modal else {
                    return Task::none();
                };
                let (req, auth) = match form.validate(loc) {
                    Ok(pair) => pair,
                    Err(msg) => {
                        form.error = Some(msg.clone());
                        self.report_error(&t!("error.input", locale = loc), &msg);
                        return Task::none();
                    }
                };
                self.modal = ModalState::None;
                self.add_device_in_flight = true;
                self.set_status(&t!("status.deploying_certs", locale = loc));
                let config_dir = self.manager.config_dir().to_path_buf();
                let existing_ids: Vec<String> = self
                    .manager
                    .devices()
                    .iter()
                    .map(|d| d.id.clone())
                    .collect();
                Task::perform(
                    run_detached_blocking("qwp-gui-add-dev", move || {
                        DeviceManager::provision_new_device(&config_dir, &existing_ids, req, &auth)
                            .map_err(|e| format!("{e:#}"))
                    }),
                    Message::AddDeviceFinished,
                )
            }
            Message::AddDeviceFinished(res) => {
                let loc = self.locale();
                self.add_device_in_flight = false;
                match res {
                    Ok(dev) => match self.manager.commit_added_device(dev) {
                        Ok(dev) => {
                            self.selected_device_id = Some(dev.id.clone());
                            self.selected_app_id = None;
                            self.app_form = None;
                            self.set_status(&t!("status.added_device", locale = loc, name = &dev.name));
                            return self.spawn_fetch_remote_apps();
                        }
                        Err(err) => {
                            let msg = format!("{err:#}");
                            self.report_error(&t!("error.add_device", locale = loc), &msg);
                        }
                    },
                    Err(err) => {
                        self.report_error(&t!("error.add_device", locale = loc), &err);
                    }
                }
                Task::none()
            }

            Message::OpenSshActionModal(action) => {
                self.app_menu_open = false;
                if let Some(dev) = self.selected_device() {
                    self.modal =
                        ModalState::SshAction(SshActionForm::for_device(action, dev));
                    return operation::focus(Id::new(ID_SSH_ACTION_PASSWORD));
                }
                Task::none()
            }
            Message::SshActionPasswordChanged(v) => {
                if let ModalState::SshAction(ref mut f) = self.modal {
                    f.ssh_password = v;
                }
                Task::none()
            }
            Message::SshActionForceLocalToggled(v) => {
                if let ModalState::SshAction(ref mut f) = self.modal {
                    f.force_local_remove = v;
                }
                Task::none()
            }
            Message::SubmitSshAction => {
                let loc = self.locale();
                let ModalState::SshAction(form) = self.modal.clone() else {
                    return Task::none();
                };
                let dev_id = form.device_id.clone();
                let dev_name = form.device_name.clone();
                if self.in_flight_ssh_devices.contains(&dev_id) {
                    self.set_status(&t!(
                        "status.operation_in_progress",
                        locale = loc,
                        name = &dev_name
                    ));
                    return Task::none();
                }
                let Some(dev_snapshot) = self.manager.get_device(&dev_id).cloned() else {
                    self.modal = ModalState::None;
                    return Task::none();
                };
                self.modal = ModalState::None;
                self.in_flight_ssh_devices.insert(dev_id.clone());
                let auth = form.to_auth();
                let force_local = form.force_local_remove;

                match form.action {
                    SshDialogAction::StartServer => self.spawn_active_sessions_probe(
                        RestartConfirmAction::StartServer,
                        dev_snapshot,
                        auth,
                    ),
                    SshDialogAction::ReissueCerts => self.spawn_active_sessions_probe(
                        RestartConfirmAction::ReissueCerts,
                        dev_snapshot,
                        auth,
                    ),
                    SshDialogAction::RemoveDevice => {
                        self.set_status(&t!(
                            "status.removing_device",
                            locale = loc,
                            name = &dev_name
                        ));
                        let dev_id_done = dev_id.clone();
                        let name_done = dev_name.clone();
                        Task::perform(
                            run_detached_blocking("qwp-gui-ssh", move || {
                                if force_local {
                                    Ok(())
                                } else {
                                    DeviceManager::remove_remote_device_ssh(&dev_snapshot, &auth)
                                        .map_err(|e| format!("{e:#}"))
                                }
                            }),
                            move |result| Message::RemoveDeviceFinished {
                                device_id: dev_id_done,
                                device_name: name_done,
                                result,
                            },
                        )
                    }
                }
            }
            Message::SshActionProbeFinished {
                action,
                device_id,
                device_name,
                auth,
                active_sessions,
            } => {
                if let Some((count, labels)) = active_sessions.filter(|(c, _)| *c > 0) {
                    self.modal = ModalState::ConfirmRestartServer(ConfirmRestartServerState {
                        action,
                        device_id,
                        device_name,
                        auth,
                        active_count: count,
                        active_labels: labels,
                    });
                    return Task::none();
                }
                match action {
                    RestartConfirmAction::StartServer => {
                        self.spawn_start_server_task(device_id, device_name, auth)
                    }
                    RestartConfirmAction::ReissueCerts => {
                        self.spawn_reissue_certs_task(device_id, device_name, auth)
                    }
                }
            }
            Message::ConfirmRestartServer => {
                let ModalState::ConfirmRestartServer(state) =
                    std::mem::replace(&mut self.modal, ModalState::None)
                else {
                    return Task::none();
                };
                match state.action {
                    RestartConfirmAction::StartServer => {
                        self.spawn_start_server_task(state.device_id, state.device_name, state.auth)
                    }
                    RestartConfirmAction::ReissueCerts => {
                        self.spawn_reissue_certs_task(state.device_id, state.device_name, state.auth)
                    }
                }
            }
            Message::StartServerFinished {
                device_id,
                device_name,
                result,
            } => {
                let loc = self.locale();
                self.in_flight_ssh_devices.remove(&device_id);
                match result {
                    Ok(()) => {
                        self.set_status(&t!(
                            "status.started_server",
                            locale = loc,
                            name = &device_name
                        ));
                        return self.spawn_fetch_remote_apps();
                    }
                    Err(err) => {
                        self.report_error(&t!("error.start_server", locale = loc), &err);
                    }
                }
                Task::none()
            }
            Message::ReissueCertsFinished {
                device_id,
                device_name,
                result,
            } => {
                let loc = self.locale();
                self.in_flight_ssh_devices.remove(&device_id);
                match result {
                    Ok(()) => {
                        if let Err(err) = self
                            .manager
                            .finish_reissue_certificates(&device_id, &self.client_bin)
                        {
                            let msg = format!("{err:#}");
                            self.report_error(&t!("error.reissue_certs", locale = loc), &msg);
                        } else {
                            self.set_status(&t!(
                                "status.reissued_certs",
                                locale = loc,
                                name = &device_name
                            ));
                        }
                    }
                    Err(err) => {
                        self.report_error(&t!("error.reissue_certs", locale = loc), &err);
                    }
                }
                Task::none()
            }
            Message::RemoveDeviceFinished {
                device_id,
                device_name,
                result,
            } => {
                let loc = self.locale();
                self.in_flight_ssh_devices.remove(&device_id);
                match result {
                    Ok(()) => {
                        if let Err(err) = self.manager.commit_remove_local_device(&device_id) {
                            let msg = format!("{err:#}");
                            self.report_error(&t!("error.remove_device", locale = loc), &msg);
                            return Task::none();
                        }
                        match clear_device_diagnostics(self.manager.config_dir(), &device_id) {
                            Ok(updated_diag) => {
                                self.diagnostics = updated_diag;
                                self.diagnostics_mtime =
                                    AppDiagnosticsFile::file_mtime(self.manager.config_dir());
                            }
                            Err(err) => {
                                tracing::warn!(error = %err, device_id = %device_id, "failed clearing device diagnostics");
                            }
                        }
                        self.selected_device_id =
                            self.manager.devices().first().map(|d| d.id.clone());
                        self.selected_app_id = None;
                        self.app_form = None;
                        self.set_status(&t!(
                            "status.removed_device",
                            locale = loc,
                            name = &device_name
                        ));
                    }
                    Err(err) => {
                        self.report_error(&t!("error.remove_device", locale = loc), &err);
                    }
                }
                Task::none()
            }

            Message::OpenDeviceSettingsModal(dev_id) => {
                self.app_menu_open = false;
                if let Some(dev) = self.manager.get_device(&dev_id) {
                    self.modal = ModalState::DeviceSettings(DeviceSettingsForm::from_device(dev));
                    return operation::focus(Id::new(ID_DEV_SET_REMOTE_BIN));
                }
                Task::none()
            }
            Message::DevSettingsProfileChanged(preset) => {
                if let ModalState::DeviceSettings(ref mut f) = self.modal {
                    f.profile = preset;
                }
                Task::none()
            }
            Message::DevSettingsBulkChanged(v) => {
                if let ModalState::DeviceSettings(ref mut f) = self.modal {
                    f.bulk_threshold_kb = v;
                }
                Task::none()
            }
            Message::DevSettingsCompressChanged(v) => {
                if let ModalState::DeviceSettings(ref mut f) = self.modal {
                    f.compress = v;
                }
                Task::none()
            }
            Message::DevSettingsVideoChanged(v) => {
                if let ModalState::DeviceSettings(ref mut f) = self.modal {
                    f.video = v;
                }
                Task::none()
            }
            Message::DevSettingsNoGpuToggled(v) => {
                if let ModalState::DeviceSettings(ref mut f) = self.modal {
                    f.no_gpu = v;
                }
                Task::none()
            }
            Message::DevSettingsThreadsChanged(v) => {
                if let ModalState::DeviceSettings(ref mut f) = self.modal {
                    f.threads = v;
                }
                Task::none()
            }
            Message::DevSettingsXwaylandToggled(v) => {
                if let ModalState::DeviceSettings(ref mut f) = self.modal {
                    f.xwayland = v;
                }
                Task::none()
            }
            Message::DevSettingsSingleStreamToggled(v) => {
                if let ModalState::DeviceSettings(ref mut f) = self.modal {
                    f.single_stream = v;
                }
                Task::none()
            }
            Message::DevSettingsAudioChanged(mode) => {
                if let ModalState::DeviceSettings(ref mut f) = self.modal {
                    f.audio = mode;
                }
                Task::none()
            }
            Message::DevSettingsAudioMicToggled(v) => {
                if let ModalState::DeviceSettings(ref mut f) = self.modal {
                    f.audio_mic = v;
                }
                Task::none()
            }
            Message::DevSettingsAudioBitrateChanged(v) => {
                if let ModalState::DeviceSettings(ref mut f) = self.modal {
                    f.audio_bitrate_kbps = v;
                }
                Task::none()
            }
            Message::DevSettingsRemoteBinChanged(v) => {
                if let ModalState::DeviceSettings(ref mut f) = self.modal {
                    f.remote_bin = v;
                }
                Task::none()
            }
            Message::SubmitDeviceSettings => {
                let loc = self.locale();
                let ModalState::DeviceSettings(ref mut form) = self.modal else {
                    return Task::none();
                };
                let (new_opts, remote_bin) = match form.validate(loc) {
                    Ok(pair) => pair,
                    Err(msg) => {
                        form.error = Some(msg.clone());
                        self.report_error(&t!("error.device_settings", locale = loc), &msg);
                        return Task::none();
                    }
                };
                let dev_id = form.device_id.clone();
                let dev_name = form.device_name.clone();
                let bin = self.client_bin.clone();
                match self.manager.update_device_settings(
                    &dev_id,
                    new_opts,
                    Some(remote_bin),
                    &bin,
                ) {
                    Ok(_) => {
                        self.modal = ModalState::None;
                        self.sync_app_form();
                        self.set_status(&t!(
                            "status.saved_device_settings",
                            locale = loc,
                            name = &dev_name
                        ));
                    }
                    Err(err) => {
                        let msg = format!("{err:#}");
                        if let ModalState::DeviceSettings(ref mut f) = self.modal {
                            f.error = Some(msg.clone());
                        }
                        self.report_error(&t!("error.save_device_settings", locale = loc), &msg);
                    }
                }
                Task::none()
            }
        }
    }

    fn view(&self) -> Element<'_, Message> {
        views::view_root(self)
    }

    fn close_active_modal(&mut self) {
        let prev = std::mem::replace(&mut self.modal, ModalState::None);
        if let ModalState::ConfirmRestartServer(state) = prev {
            self.in_flight_ssh_devices.remove(&state.device_id);
            let loc = self.locale();
            let key = match state.action {
                RestartConfirmAction::StartServer => "status.restart_cancelled",
                RestartConfirmAction::ReissueCerts => "status.reissue_cancelled",
            };
            self.set_status(&t!(key, locale = loc, name = &state.device_name));
        }
    }

    fn spawn_active_sessions_probe(
        &mut self,
        action: RestartConfirmAction,
        dev_snapshot: quic_waypipe_core::config::RemoteDevice,
        auth: SshAuth,
    ) -> Task<Message> {
        let loc = self.locale();
        let dev_id = dev_snapshot.id.clone();
        let dev_name = dev_snapshot.name.clone();
        self.set_status(&t!(
            "status.checking_server_sessions",
            locale = loc,
            name = &dev_name
        ));
        Task::perform(
            async move {
                let dev_for_addr = dev_snapshot.clone();
                let connect = tokio::task::spawn_blocking(move || dev_for_addr.connect_addr())
                    .await
                    .ok()
                    .and_then(Result::ok)?;
                fetch_active_sessions(
                    connect,
                    &dev_snapshot.server_name,
                    &dev_snapshot.client_cert_path(),
                    &dev_snapshot.client_key_path(),
                    &dev_snapshot.server_ca_path(),
                )
                .await
                .ok()
            },
            move |active_sessions| Message::SshActionProbeFinished {
                action,
                device_id: dev_id,
                device_name: dev_name,
                auth,
                active_sessions,
            },
        )
    }

    fn spawn_reissue_certs_task(
        &mut self,
        device_id: String,
        device_name: String,
        auth: SshAuth,
    ) -> Task<Message> {
        let loc = self.locale();
        let Some(dev_snapshot) = self.manager.get_device(&device_id).cloned() else {
            self.in_flight_ssh_devices.remove(&device_id);
            return Task::none();
        };
        let config_dir = self.manager.config_dir().to_path_buf();
        self.set_status(&t!(
            "status.reissuing_certs",
            locale = loc,
            name = &device_name
        ));
        let dev_id_done = device_id.clone();
        let name_done = device_name.clone();
        Task::perform(
            run_detached_blocking("qwp-gui-ssh", move || {
                DeviceManager::reissue_certificates_remote(&config_dir, &dev_snapshot, &auth)
                    .map_err(|e| format!("{e:#}"))
            }),
            move |result| Message::ReissueCertsFinished {
                device_id: dev_id_done,
                device_name: name_done,
                result,
            },
        )
    }

    fn spawn_start_server_task(
        &mut self,
        device_id: String,
        device_name: String,
        auth: SshAuth,
    ) -> Task<Message> {
        let loc = self.locale();
        let Some(dev_snapshot) = self.manager.get_device(&device_id).cloned() else {
            self.in_flight_ssh_devices.remove(&device_id);
            return Task::none();
        };
        self.set_status(&t!(
            "status.starting_server",
            locale = loc,
            name = &device_name
        ));
        let dev_id_done = device_id.clone();
        let name_done = device_name.clone();
        Task::perform(
            run_detached_blocking("qwp-gui-ssh", move || {
                DeviceManager::start_remote_server_for_device(&dev_snapshot, &auth)
                    .map_err(|e| format!("{e:#}"))
            }),
            move |result| Message::StartServerFinished {
                device_id: dev_id_done,
                device_name: name_done,
                result,
            },
        )
    }
}

#[derive(Debug, Clone)]
enum ClientStreamEvent {
    Started(u32),
    Log {
        level: ClientLogLevel,
        source: String,
        message: String,
    },
    Finished {
        pid: Option<u32>,
        result: Result<(bool, i32, String), ClientSpawnError>,
    },
}

/// Launch `quic-waypipe-client` and stream important logs (`[QWP_LOG:ERROR]` / `[QWP_LOG:WARN]`)
/// plus child PID and final exit status back to the GUI.
fn run_client_streaming<M, F>(
    bin: PathBuf,
    args: Vec<String>,
    mut map_event: F,
) -> impl Stream<Item = M>
where
    M: Send + 'static,
    F: FnMut(ClientStreamEvent) -> M + Send + 'static,
{
    stream::channel(
        64,
        move |mut output: iced::futures::channel::mpsc::Sender<M>| async move {
            let mut cmd = tokio::process::Command::new(&bin);
            cmd.args(&args)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .kill_on_drop(true);

            let mut child = match cmd.spawn() {
                Ok(c) => c,
                Err(err) => {
                    let spawn_err = ClientSpawnError {
                        bin: bin.display().to_string(),
                        not_found: err.kind() == ErrorKind::NotFound,
                        message: err.to_string(),
                    };
                    let _ = output
                        .send(map_event(ClientStreamEvent::Finished {
                            pid: None,
                            result: Err(spawn_err),
                        }))
                        .await;
                    return;
                }
            };

            let child_pid = child.id();
            if let Some(pid) = child_pid {
                let _ = output
                    .send(map_event(ClientStreamEvent::Started(pid)))
                    .await;
            }

            let mut tail_lines: VecDeque<String> = VecDeque::with_capacity(8);
            if let Some(stderr) = child.stderr.take() {
                let mut reader = BufReader::new(stderr);
                let mut buf = Vec::with_capacity(512);
                loop {
                    buf.clear();
                    match reader.read_until(b'\n', &mut buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {
                            let raw = String::from_utf8_lossy(&buf);
                            let raw_line = raw.trim_end_matches(&['\r', '\n'][..]);
                            if raw_line.trim().is_empty() {
                                continue;
                            }
                            if let Some((level, source, message)) =
                                parse_important_client_log_line(raw_line)
                            {
                                let _ = output
                                    .send(map_event(ClientStreamEvent::Log {
                                        level,
                                        source,
                                        message,
                                    }))
                                    .await;
                            } else {
                                if tail_lines.len() == 8 {
                                    tail_lines.pop_front();
                                }
                                tail_lines.push_back(raw_line.to_string());
                            }
                        }
                    }
                }
            }

            let result = match child.wait().await {
                Ok(status) => {
                    let code = status.code().unwrap_or(1);
                    let detail = if status.success() {
                        String::new()
                    } else {
                        tail_lines.make_contiguous().join("\n")
                    };
                    Ok((status.success(), code, detail))
                }
                Err(err) => Err(ClientSpawnError {
                    bin: bin.display().to_string(),
                    not_found: err.kind() == ErrorKind::NotFound,
                    message: err.to_string(),
                }),
            };

            let _ = output
                .send(map_event(ClientStreamEvent::Finished {
                    pid: child_pid,
                    result,
                }))
                .await;
        },
    )
}

async fn open_url_command_with_bin(bin: PathBuf, url: String) -> Result<(), (bool, String)> {
    let mut cmd = tokio::process::Command::new(&bin);
    cmd.arg(&url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    match cmd.spawn() {
        Ok(mut child) => {
            // Observe briefly so immediate non-zero exit (e.g. bad desktop handler) is reported.
            match tokio::time::timeout(Duration::from_millis(250), child.wait()).await {
                Ok(Ok(status)) if !status.success() => {
                    let mut err_buf = String::new();
                    if let Some(mut stderr) = child.stderr.take() {
                        let _ = tokio::io::AsyncReadExt::read_to_string(&mut stderr, &mut err_buf)
                            .await;
                    }
                    let detail = if !err_buf.trim().is_empty() {
                        err_buf.trim().to_string()
                    } else {
                        format!("{} exited with status {status}", bin.display())
                    };
                    Err((false, detail))
                }
                Ok(Err(err)) => Err((err.kind() == ErrorKind::NotFound, err.to_string())),
                Ok(Ok(_)) | Err(_) => Ok(()),
            }
        }
        Err(err) => Err((err.kind() == ErrorKind::NotFound, err.to_string())),
    }
}

async fn open_url_command(url: String) -> Result<(), (bool, String)> {
    open_url_command_with_bin(PathBuf::from("xdg-open"), url).await
}

fn spawn_gui_warn_notification(title: &str, detail: &str) {
    if std::env::var("QWP_DISABLE_DESKTOP_NOTIFY").ok().as_deref() == Some("1") {
        return;
    }
    #[cfg(unix)]
    {
        let has_wayland = std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty());
        let has_x11 = std::env::var_os("DISPLAY").is_some_and(|v| !v.is_empty());
        if !has_wayland && !has_x11 {
            return;
        }
    }
    let title = title.to_string();
    let body = detail.to_string();
    let _ = std::thread::Builder::new()
        .name("qwp-gui-warn-notify".to_string())
        .spawn(move || {
            let notify_res = Command::new("notify-send")
                .args([
                    "-a",
                    "quic-waypipe",
                    "-u",
                    "normal",
                    "-i",
                    "dialog-warning",
                    "--",
                    &title,
                    &body,
                ])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
            if matches!(notify_res, Ok(st) if st.success()) {
                return;
            }
            let _ = Command::new("gdbus")
                .args([
                    "call",
                    "--session",
                    "--dest",
                    "org.freedesktop.Notifications",
                    "--object-path",
                    "/org/freedesktop/Notifications",
                    "--method",
                    "org.freedesktop.Notifications.Notify",
                    "quic-waypipe",
                    "0",
                    "dialog-warning",
                    &title,
                    &body,
                    "[]",
                    "{}",
                    "5000",
                ])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        });
}

/// Run a blocking operation on a detached OS thread so `tokio::runtime::Runtime::drop()`
/// does not wait on hung SSH operations when the GUI exits.
async fn run_detached_blocking<T, F>(thread_name: &'static str, f: F) -> Result<T, String>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, String> + Send + 'static,
{
    let (tx, rx) = tokio::sync::oneshot::channel();
    if let Err(err) = std::thread::Builder::new()
        .name(thread_name.to_string())
        .spawn(move || {
            let _ = tx.send(f());
        })
    {
        return Err(format!("task failed: {err}"));
    }
    rx.await
        .unwrap_or_else(|err| Err(format!("task failed: {err}")))
}

const ID_ALREADY_RUNNING_OK_BTN: &str = "already_running_ok_btn";

fn format_already_running_message(locale: &str, existing_pid: Option<u32>) -> String {
    match existing_pid {
        Some(pid) => t!("already_running.message_with_pid", locale = locale, pid = pid).into_owned(),
        None => t!("already_running.message", locale = locale).into_owned(),
    }
}

fn should_skip_already_running_dialog() -> bool {
    if std::env::var("QWP_GUI_NO_DIALOG").ok().as_deref() == Some("1") {
        return true;
    }
    #[cfg(unix)]
    {
        let has_wayland = std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty());
        let has_x11 = std::env::var_os("DISPLAY").is_some_and(|v| !v.is_empty());
        if !has_wayland && !has_x11 {
            return true;
        }
    }
    false
}

#[derive(Debug, Clone)]
struct AlreadyRunningDialog {
    prefs: GuiPreferences,
    system_mode: iced::theme::Mode,
    existing_pid: Option<u32>,
}

#[derive(Debug, Clone)]
enum AlreadyRunningDialogMessage {
    SystemThemeChanged(iced::theme::Mode),
    ConfirmOk,
}

impl AlreadyRunningDialog {
    fn boot(prefs: GuiPreferences, existing_pid: Option<u32>) -> (Self, Task<AlreadyRunningDialogMessage>) {
        let dialog = Self {
            prefs,
            system_mode: iced::theme::Mode::Dark,
            existing_pid,
        };
        let tasks = Task::batch([
            system::theme().map(AlreadyRunningDialogMessage::SystemThemeChanged),
            operation::focus(Id::new(ID_ALREADY_RUNNING_OK_BTN)),
        ]);
        (dialog, tasks)
    }

    fn locale(&self) -> &'static str {
        self.prefs.language.resolve().as_str()
    }

    fn title(&self) -> String {
        let loc = self.locale();
        format!("{APP_NAME} - {}", t!("already_running.title", locale = loc))
    }

    fn theme(&self) -> Theme {
        let is_dark = theme::resolve_is_dark(self.prefs.theme, self.system_mode);
        theme::build_iced_theme(is_dark)
    }

    fn subscription(&self) -> Subscription<AlreadyRunningDialogMessage> {
        let theme_sub = system::theme_changes().map(AlreadyRunningDialogMessage::SystemThemeChanged);
        let keys_sub = event::listen_with(|evt, _status, _window_id| match evt {
            iced::Event::Keyboard(keyboard::Event::KeyPressed {
                key: Key::Named(Named::Enter | Named::Escape),
                ..
            }) => Some(AlreadyRunningDialogMessage::ConfirmOk),
            _ => None,
        });
        Subscription::batch([theme_sub, keys_sub])
    }

    fn update(
        &mut self,
        message: AlreadyRunningDialogMessage,
    ) -> Task<AlreadyRunningDialogMessage> {
        match message {
            AlreadyRunningDialogMessage::SystemThemeChanged(mode) => {
                self.system_mode = mode;
                Task::none()
            }
            AlreadyRunningDialogMessage::ConfirmOk => iced::exit(),
        }
    }

    fn view(&self) -> Element<'_, AlreadyRunningDialogMessage> {
        let is_dark = theme::resolve_is_dark(self.prefs.theme, self.system_mode);
        let p = QwpPalette::for_mode(is_dark);
        let loc = self.locale();
        let body = format_already_running_message(loc, self.existing_pid);

        let info_row = row![
            container(icons::icon_svg(icons::warning_handle(), 28.0, p.warning_text))
                .padding([2, 0]),
            column![
                text(t!("already_running.title", locale = loc))
                    .size(14)
                    .font(Font {
                        weight: iced::font::Weight::Bold,
                        ..Font::DEFAULT
                    })
                    .color(p.text_header),
                text(body).size(13).color(p.text_secondary),
            ]
            .spacing(6)
            .width(Length::Fill),
        ]
        .spacing(14)
        .align_y(Alignment::Start);

        let footer = row![
            space::horizontal(),
            focusable::focusable(
                button(text(t!("actions.ok", locale = loc)).size(13))
                    .padding([6, 18])
                    .style(theme::primary_button_style(p))
                    .on_press(AlreadyRunningDialogMessage::ConfirmOk),
                Some(AlreadyRunningDialogMessage::ConfirmOk),
            )
            .id(Id::new(ID_ALREADY_RUNNING_OK_BTN)),
        ]
        .align_y(Alignment::Center);

        container(
            column![info_row, space::vertical(), footer]
                .spacing(14)
                .width(Length::Fill)
                .height(Length::Fill),
        )
        .width(Length::Fill)
        .height(Length::Fill)
        .padding(18)
        .style(theme::pane_style(p))
        .into()
    }
}

fn show_already_running_dialog(prefs: GuiPreferences, existing_pid: Option<u32>) -> Result<()> {
    let window_settings = window::Settings {
        size: Size::new(440.0, 175.0),
        resizable: false,
        decorations: true,
        platform_specific: window::settings::PlatformSpecific {
            application_id: "info.daily_life.quic_waypipe.manager".to_string(),
            ..Default::default()
        },
        ..Default::default()
    };

    iced::application(
        move || AlreadyRunningDialog::boot(prefs, existing_pid),
        AlreadyRunningDialog::update,
        AlreadyRunningDialog::view,
    )
    .title(AlreadyRunningDialog::title)
    .theme(AlreadyRunningDialog::theme)
    .subscription(AlreadyRunningDialog::subscription)
    .window(window_settings)
    .run()?;

    Ok(())
}

const ID_ERROR_DIALOG_OK_BTN: &str = "error_dialog_ok_btn";

#[derive(Debug, Clone)]
struct ErrorDialog {
    prefs: GuiPreferences,
    system_mode: iced::theme::Mode,
    title_text: String,
    body_text: String,
}

#[derive(Debug, Clone)]
enum ErrorDialogMessage {
    SystemThemeChanged(iced::theme::Mode),
    CopyDetails,
    ConfirmOk,
}

impl ErrorDialog {
    fn boot(
        prefs: GuiPreferences,
        title_text: String,
        body_text: String,
    ) -> (Self, Task<ErrorDialogMessage>) {
        let dialog = Self {
            prefs,
            system_mode: iced::theme::Mode::Dark,
            title_text,
            body_text,
        };
        let tasks = Task::batch([
            system::theme().map(ErrorDialogMessage::SystemThemeChanged),
            operation::focus(Id::new(ID_ERROR_DIALOG_OK_BTN)),
        ]);
        (dialog, tasks)
    }

    fn locale(&self) -> &'static str {
        self.prefs.language.resolve().as_str()
    }

    fn title(&self) -> String {
        format!("{APP_NAME} - {}", self.title_text)
    }

    fn theme(&self) -> Theme {
        let is_dark = theme::resolve_is_dark(self.prefs.theme, self.system_mode);
        theme::build_iced_theme(is_dark)
    }

    fn subscription(&self) -> Subscription<ErrorDialogMessage> {
        let theme_sub = system::theme_changes().map(ErrorDialogMessage::SystemThemeChanged);
        let keys_sub = event::listen_with(|evt, _status, _window_id| match evt {
            iced::Event::Keyboard(keyboard::Event::KeyPressed {
                key: Key::Named(Named::Enter | Named::Escape),
                ..
            }) => Some(ErrorDialogMessage::ConfirmOk),
            _ => None,
        });
        Subscription::batch([theme_sub, keys_sub])
    }

    fn update(&mut self, message: ErrorDialogMessage) -> Task<ErrorDialogMessage> {
        match message {
            ErrorDialogMessage::SystemThemeChanged(mode) => {
                self.system_mode = mode;
                Task::none()
            }
            ErrorDialogMessage::CopyDetails => {
                clipboard::write(format!("{}\n\n{}", self.title_text, self.body_text))
            }
            ErrorDialogMessage::ConfirmOk => iced::exit(),
        }
    }

    fn view(&self) -> Element<'_, ErrorDialogMessage> {
        let is_dark = theme::resolve_is_dark(self.prefs.theme, self.system_mode);
        let p = QwpPalette::for_mode(is_dark);
        let loc = self.locale();

        let body_scroll = scrollable(
            text(&self.body_text)
                .size(12.5)
                .color(p.text_secondary),
        )
        .height(Length::Fill)
        .width(Length::Fill)
        .style(theme::scrollable_style(p));

        let info_row = row![
            container(icons::icon_svg(icons::warning_handle(), 28.0, p.danger_text))
                .padding([2, 0]),
            column![
                text(&self.title_text)
                    .size(14)
                    .font(Font {
                        weight: iced::font::Weight::Bold,
                        ..Font::DEFAULT
                    })
                    .color(p.danger_text),
                body_scroll,
            ]
            .spacing(8)
            .width(Length::Fill)
            .height(Length::Fill),
        ]
        .spacing(14)
        .height(Length::Fill)
        .align_y(Alignment::Start);

        let footer = row![
            focusable::focusable(
                button(text(t!("error.copy_details", locale = loc)).size(12))
                    .padding([6, 14])
                    .style(theme::secondary_button_style(p))
                    .on_press(ErrorDialogMessage::CopyDetails),
                Some(ErrorDialogMessage::CopyDetails),
            ),
            space::horizontal(),
            focusable::focusable(
                button(text(t!("actions.ok", locale = loc)).size(13))
                    .padding([6, 18])
                    .style(theme::primary_button_style(p))
                    .on_press(ErrorDialogMessage::ConfirmOk),
                Some(ErrorDialogMessage::ConfirmOk),
            )
            .id(Id::new(ID_ERROR_DIALOG_OK_BTN)),
        ]
        .align_y(Alignment::Center);

        container(
            column![info_row, footer]
                .spacing(14)
                .width(Length::Fill)
                .height(Length::Fill),
        )
        .width(Length::Fill)
        .height(Length::Fill)
        .padding(18)
        .style(theme::pane_style(p))
        .into()
    }
}

fn show_error_dialog(prefs: GuiPreferences, title: String, body: String) -> Result<()> {
    let window_settings = window::Settings {
        size: Size::new(540.0, 260.0),
        min_size: Some(Size::new(420.0, 200.0)),
        resizable: true,
        decorations: true,
        platform_specific: window::settings::PlatformSpecific {
            application_id: "info.daily_life.quic_waypipe.error".to_string(),
            ..Default::default()
        },
        ..Default::default()
    };

    iced::application(
        move || ErrorDialog::boot(prefs, title.clone(), body.clone()),
        ErrorDialog::update,
        ErrorDialog::view,
    )
    .title(ErrorDialog::title)
    .theme(ErrorDialog::theme)
    .subscription(ErrorDialog::subscription)
    .window(window_settings)
    .run()?;

    Ok(())
}

/// Display a standalone fatal error dialog without acquiring the main GUI single-instance lock.
pub fn run_error_dialog_mode(
    config_dir: Option<PathBuf>,
    title: Option<String>,
    message: Option<String>,
) -> Result<i32> {
    let cfg_dir = config_dir.unwrap_or_else(default_config_dir);
    let prefs = GuiPreferences::load_or_default(&cfg_dir);
    let loc = prefs.language.resolve().as_str();
    let title_str = title
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .unwrap_or_else(|| t!("error.client_launch", locale = loc).into_owned());
    let body_str = message
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .unwrap_or_else(|| title_str.clone());

    if !should_skip_already_running_dialog() {
        show_error_dialog(prefs, title_str, body_str)?;
    }
    Ok(0)
}

fn report_startup_fatal_error(cfg_dir: &Path, prefs: GuiPreferences, detail: &str) {
    let loc = prefs.language.resolve().as_str();
    let title = t!("error.startup_failed_title", locale = loc).into_owned();
    record_error_log_and_stderr(
        cfg_dir,
        ErrorLogLevel::Error,
        "gui",
        "startup",
        &title,
        detail,
        None,
        None,
    );
    if !should_skip_already_running_dialog() {
        if let Err(err) = show_error_dialog(prefs, title, detail.to_string()) {
            tracing::warn!(error = %err, "failed displaying startup error dialog");
        }
    }
}

/// Launch the 3-pane Iced management GUI.
pub fn run_gui(
    config_dir: Option<PathBuf>,
    applications_dir: Option<PathBuf>,
    client_bin_override: Option<PathBuf>,
) -> Result<i32> {
    let cfg_dir = config_dir.unwrap_or_else(default_config_dir);
    let apps_dir = applications_dir.unwrap_or_else(default_local_applications_dir);
    let prefs = GuiPreferences::load_or_default(&cfg_dir);

    let _instance_guard = match acquire_single_instance(&cfg_dir) {
        Ok(InstanceAcquireOutcome::Primary(guard)) => guard,
        Ok(InstanceAcquireOutcome::AlreadyRunning { existing_pid }) => {
            let loc = prefs.language.resolve().as_str();
            let msg = format_already_running_message(loc, existing_pid);
            tracing::warn!(existing_pid = ?existing_pid, "{msg}");
            eprintln!("{msg}");
            if !should_skip_already_running_dialog() {
                if let Err(err) = show_already_running_dialog(prefs, existing_pid) {
                    tracing::warn!(error = %err, "failed displaying already-running dialog");
                }
            }
            return Ok(0);
        }
        Err(err) => {
            let detail = format!("{err:#}");
            report_startup_fatal_error(&cfg_dir, prefs, &detail);
            return Err(err);
        }
    };

    let manager = match DeviceManager::load_or_init(cfg_dir.clone(), apps_dir) {
        Ok(m) => m,
        Err(err) => {
            let detail = format!("{err:#}");
            report_startup_fatal_error(&cfg_dir, prefs, &detail);
            return Err(err);
        }
    };
    let client_bin = resolve_client_bin(client_bin_override);

    let boot_cfg = BootConfig {
        manager,
        prefs,
        client_bin,
    };

    let window_settings = window::Settings {
        size: Size::new(1180.0, 740.0),
        min_size: Some(Size::new(960.0, 540.0)),
        decorations: true,
        platform_specific: window::settings::PlatformSpecific {
            application_id: "info.daily_life.quic_waypipe.manager".to_string(),
            ..Default::default()
        },
        ..Default::default()
    };

    iced::application(
        move || GuiApp::boot(boot_cfg.clone()),
        GuiApp::update,
        GuiApp::view,
    )
    .title(APP_NAME)
    .theme(GuiApp::theme)
    .subscription(GuiApp::subscription)
    .window(window_settings)
    .run()?;

    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::{
        open_url_command_with_bin, run_client_streaming, run_detached_blocking, ClientLogLevel,
        ClientStreamEvent,
    };
    use iced::futures::StreamExt;
    use std::path::PathBuf;
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    #[cfg(unix)]
    struct TempFileGuard(PathBuf);

    #[cfg(unix)]
    impl Drop for TempFileGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    #[cfg(unix)]
    fn is_process_running(pid: u32) -> bool {
        let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
            return false;
        };
        let Some(after_comm) = stat.rsplit_once(')').map(|(_, rest)| rest) else {
            return false;
        };
        let Some(state) = after_comm.split_whitespace().next() else {
            return false;
        };
        state != "Z" && state != "X"
    }

    #[cfg(unix)]
    #[test]
    fn test_launch_command_does_not_block_runtime_drop_and_kills_child() {
        let pid_file = std::env::temp_dir().join(format!(
            "qwp-gui-test-pid-{}-{:?}.txt",
            std::process::id(),
            std::thread::current().id()
        ));
        let _guard = TempFileGuard(pid_file.clone());
        let _ = std::fs::remove_file(&pid_file);

        let rt = tokio::runtime::Runtime::new().unwrap();
        let pid_arg = pid_file.display().to_string();
        rt.spawn(async move {
            let mut stream = std::pin::pin!(run_client_streaming(
                PathBuf::from("sh"),
                vec![
                    "-c".to_string(),
                    "echo $$ > \"$1\"; exec sleep 60".to_string(),
                    "_".to_string(),
                    pid_arg,
                ],
                |e| e,
            ));
            while stream.next().await.is_some() {}
        });

        let wait_deadline = Instant::now() + Duration::from_secs(3);
        let child_pid = loop {
            if let Ok(raw) = std::fs::read_to_string(&pid_file) {
                if let Ok(pid) = raw.trim().parse::<u32>() {
                    break pid;
                }
            }
            assert!(
                Instant::now() < wait_deadline,
                "timed out waiting for child pid file"
            );
            std::thread::sleep(Duration::from_millis(10));
        };

        let drop_start = Instant::now();
        drop(rt);
        assert!(
            drop_start.elapsed() < Duration::from_secs(2),
            "runtime drop blocked on active test launch task ({:?})",
            drop_start.elapsed()
        );

        let kill_deadline = Instant::now() + Duration::from_secs(2);
        while is_process_running(child_pid) {
            assert!(
                Instant::now() < kill_deadline,
                "child process {child_pid} still running after runtime drop"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[cfg(unix)]
    #[test]
    fn test_streaming_client_captures_logs_on_exit_zero_and_tail_on_failure() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let events_ok: Vec<ClientStreamEvent> = run_client_streaming(
                PathBuf::from("sh"),
                vec![
                    "-c".to_string(),
                    "echo '[QWP_LOG:WARN][audio] pulse missing' >&2; exit 0".to_string(),
                ],
                |e| e,
            )
            .collect()
            .await;

            assert!(events_ok.iter().any(|e| matches!(
                e,
                ClientStreamEvent::Log {
                    level: ClientLogLevel::Warn,
                    source,
                    message
                } if source == "audio" && message == "pulse missing"
            )));
            assert!(events_ok.iter().any(|e| matches!(
                e,
                ClientStreamEvent::Finished {
                    result: Ok((true, 0, _)),
                    ..
                }
            )));

            let events_err: Vec<ClientStreamEvent> = run_client_streaming(
                PathBuf::from("sh"),
                vec![
                    "-c".to_string(),
                    "echo '[QWP_LOG:ERROR][server] boom' >&2; echo 'raw tail line' >&2; exit 7"
                        .to_string(),
                ],
                |e| e,
            )
            .collect()
            .await;

            assert!(events_err.iter().any(|e| matches!(
                e,
                ClientStreamEvent::Finished {
                    result: Ok((false, 7, detail)),
                    ..
                } if detail.contains("raw tail line")
            )));

            let events_missing: Vec<ClientStreamEvent> = run_client_streaming(
                PathBuf::from("/nonexistent/qwp-missing-client-bin"),
                vec![],
                |e| e,
            )
            .collect()
            .await;
            assert!(events_missing.iter().any(|e| matches!(
                e,
                ClientStreamEvent::Finished {
                    pid: None,
                    result: Err(err),
                } if err.not_found
            )));

            let open_err = open_url_command_with_bin(
                PathBuf::from("/nonexistent/qwp-missing-xdg-open"),
                "https://example.com".to_string(),
            )
            .await
            .unwrap_err();
            assert!(open_err.0);
        });
    }

    #[test]
    fn detached_blocking_does_not_block_runtime_drop() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();

        rt.spawn(async move {
            let _ = run_detached_blocking("qwp-test-detached", move || {
                let _ = started_tx.send(());
                let _ = release_rx.recv_timeout(Duration::from_secs(10));
                Ok(())
            })
            .await;
        });

        started_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("detached blocking thread should start");

        let drop_start = Instant::now();
        drop(rt);
        assert!(
            drop_start.elapsed() < Duration::from_secs(1),
            "runtime drop blocked on detached blocking thread ({:?})",
            drop_start.elapsed()
        );

        let _ = release_tx.send(());
    }

    #[test]
    fn detached_blocking_returns_result() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let ok = run_detached_blocking("qwp-test-ok", || Ok(42u32)).await;
            assert_eq!(ok, Ok(42));

            let err = run_detached_blocking::<u32, _>("qwp-test-err", || {
                Err("ssh failed".to_string())
            })
            .await;
            assert_eq!(err, Err("ssh failed".to_string()));
        });
    }
}
