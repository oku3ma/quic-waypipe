use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use clap::Parser;

use quic_waypipe_core::config::{AppQuicOptions, DeviceQuicOptions};
use quic_waypipe_core::control::{AudioMode, RemoteDesktopApp};
use quic_waypipe_core::profile::ProfilePreset;
use quic_waypipe_gui::cli::GuiCli;
use quic_waypipe_gui::client_bin::resolve_client_bin_with_exe;
use quic_waypipe_gui::desktop_install::{build_client_cli_args, generate_local_desktop_content};
use quic_waypipe_gui::device_manager::{
    AddDeviceRequest, DeviceManager, SshAuth, REMOTE_PROVISION_OK_MARKER,
};
use quic_waypipe_gui::single_instance::{acquire_single_instance, InstanceAcquireOutcome};

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(prefix: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("{prefix}-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn path(&self) -> &PathBuf {
        &self.0
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn test_build_client_cli_args_and_desktop_content_omit_client_subcommand() {
    let args = build_client_cli_args(
        "dev-1",
        Some("firefox.desktop"),
        Some(PathBuf::from("/tmp/cfg").as_path()),
        &AppQuicOptions {
            compress: Some("lz4".to_string()),
            video: Some("h264,swenc".to_string()),
            no_gpu: true,
            threads: Some(4),
            xwayland: false,
            audio: AudioMode::Opus,
            audio_mic: true,
            audio_bitrate_kbps: Some(64),
        },
        &["firefox".to_string(), "--new-window".to_string()],
    );
    assert_eq!(args[0], "--device");
    assert_eq!(args[1], "dev-1");
    assert!(args.windows(2).any(|w| w == ["--app-id", "firefox.desktop"]));
    assert!(!args.contains(&"client".to_string()));
    assert!(!args.contains(&"--bulk-threshold-kb".to_string()));
    assert!(args.windows(2).any(|w| w == ["--compress", "lz4"]));
    assert!(args.windows(2).any(|w| w == ["--video", "h264,swenc"]));
    assert!(args.contains(&"--no-gpu".to_string()));
    assert!(args.windows(2).any(|w| w == ["--threads", "4"]));
    assert!(args.contains(&"--no-xwayland".to_string()));
    assert!(args.windows(2).any(|w| w == ["--audio", "opus"]));
    assert!(args.contains(&"--audio-mic".to_string()));
    assert!(args.windows(2).any(|w| w == ["--audio-bitrate-kbps", "64"]));

    let app = RemoteDesktopApp {
        id: "firefox.desktop".to_string(),
        name: "Firefox".to_string(),
        generic_name: None,
        comment: None,
        exec: "firefox %u".to_string(),
        command_args: vec!["firefox".to_string()],
        icon: None,
        categories: vec![],
        terminal: false,
        startup_wm_class: None,
    };
    let desktop = generate_local_desktop_content(
        &PathBuf::from("/opt/qwp/quic-waypipe-client"),
        "dev-1",
        "Dev One",
        None,
        None,
        &app,
        &AppQuicOptions::default(),
    );
    assert!(desktop.contains(
        "Exec=/opt/qwp/quic-waypipe-client --device dev-1 --app-id firefox.desktop --gpu --xwayland --audio none -- firefox"
    ));
    assert!(!desktop.contains("quic-waypipe-client client"));
}

#[test]
fn test_resolve_client_bin_precedence() {
    let dir = TempDirGuard::new("qwp-resolve-bin");
    let gui_exe = dir.path().join("quic-waypipe-gui");
    let sibling_client = dir.path().join("quic-waypipe-client");
    std::fs::write(&gui_exe, "#!/bin/sh\nexit 0\n").unwrap();
    std::fs::write(&sibling_client, "#!/bin/sh\nexit 0\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&sibling_client, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    // 1. Explicit --client-bin takes highest priority
    assert_eq!(
        resolve_client_bin_with_exe(
            Some(PathBuf::from("/custom/client")),
            Some("/env/client".to_string()),
            Some(gui_exe.clone()),
        ),
        PathBuf::from("/custom/client")
    );

    // 2. QWP_CLIENT_BIN env takes priority over sibling
    assert_eq!(
        resolve_client_bin_with_exe(
            None,
            Some("/env/client".to_string()),
            Some(gui_exe.clone()),
        ),
        PathBuf::from("/env/client")
    );

    // 3. Sibling executable next to quic-waypipe-gui is auto-detected
    assert_eq!(
        resolve_client_bin_with_exe(None, None, Some(gui_exe)),
        sibling_client
    );
}

#[test]
fn test_device_manager_remote_bin_update_and_gui_cli_parsing() {
    let dir = TempDirGuard::new("qwp-gui-mgr");
    let cfg_dir = dir.path().join("cfg");
    let apps_dir = dir.path().join("apps");
    let mock_ssh = dir.path().join("mock-ssh.sh");
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(
            &mock_ssh,
            format!("#!/bin/sh\ncat >/dev/null\nprintf '%s\\n' '{REMOTE_PROVISION_OK_MARKER}'\n"),
        )
        .unwrap();
        std::fs::set_permissions(&mock_ssh, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    let mut mgr = DeviceManager::load_or_init(cfg_dir.clone(), apps_dir.clone()).unwrap();
    let dev = mgr
        .add_device(
            AddDeviceRequest {
                name: "Remote Box".to_string(),
                host: "127.0.0.1".to_string(),
                quic_port: 4433,
                ssh_user: "oku".to_string(),
                ssh_port: 22,
                server_name: None,
                remote_bin: None,
            },
            &SshAuth {
                ssh_bin: mock_ssh,
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(dev.remote_bin, "quic-waypipe-server");

    let app = RemoteDesktopApp {
        id: "term.desktop".to_string(),
        name: "Terminal".to_string(),
        generic_name: None,
        comment: None,
        exec: "xterm".to_string(),
        command_args: vec!["xterm".to_string()],
        icon: None,
        categories: vec![],
        terminal: false,
        startup_wm_class: None,
    };
    mgr.set_cached_remote_apps(&dev.id, vec![app.clone()]).unwrap();
    let desktop = mgr
        .install_app(
            &dev.id,
            &app,
            AppQuicOptions::default(),
            &PathBuf::from("/old/quic-waypipe"),
            None,
        )
        .unwrap();
    assert!(std::fs::read_to_string(&desktop)
        .unwrap()
        .contains("Exec=/old/quic-waypipe "));

    let updated = mgr
        .update_device_settings(
            &dev.id,
            DeviceQuicOptions {
                profile: Some(ProfilePreset::Lan),
                ..Default::default()
            },
            Some("/opt/bin/quic-waypipe-server".to_string()),
            &PathBuf::from("/new/quic-waypipe-client"),
        )
        .unwrap();
    assert_eq!(updated.remote_bin, "/opt/bin/quic-waypipe-server");

    // Reload from disk and verify remote_bin and regenerated .desktop
    let reloaded = DeviceManager::load_or_init(cfg_dir, apps_dir).unwrap();
    assert_eq!(
        reloaded.get_device(&dev.id).unwrap().remote_bin,
        "/opt/bin/quic-waypipe-server"
    );
    let desktop_text = std::fs::read_to_string(&desktop).unwrap();
    assert!(desktop_text.contains("Exec=/new/quic-waypipe-client --device "));
    assert!(!desktop_text.contains("/old/quic-waypipe"));

    // Verify GuiCli flags and confirm removed `keygen` subcommand is rejected
    let cli = GuiCli::try_parse_from([
        "quic-waypipe-gui",
        "--log-level",
        "debug",
        "--config-dir",
        "/tmp/c",
        "--applications-dir",
        "/tmp/a",
        "--client-bin",
        "/tmp/quic-waypipe-client",
    ])
    .unwrap();
    assert_eq!(cli.log_level, "debug");
    assert_eq!(cli.config_dir, Some(PathBuf::from("/tmp/c")));
    assert_eq!(cli.applications_dir, Some(PathBuf::from("/tmp/a")));
    assert_eq!(
        cli.client_bin,
        Some(PathBuf::from("/tmp/quic-waypipe-client"))
    );
    assert!(GuiCli::try_parse_from(["quic-waypipe-gui", "keygen"]).is_err());
}

#[test]
fn test_gui_binary_exits_immediately_when_instance_lock_held() {
    let dir = TempDirGuard::new("qwp-gui-dup-bin");
    let _guard = match acquire_single_instance(dir.path()).unwrap() {
        InstanceAcquireOutcome::Primary(g) => g,
        other => panic!("expected Primary lock, got {other:?}"),
    };

    let output = std::process::Command::new(env!("CARGO_BIN_EXE_quic-waypipe-gui"))
        .arg("--config-dir")
        .arg(dir.path())
        .env("QWP_GUI_NO_DIALOG", "1")
        .env("LANG", "C")
        .env("LC_ALL", "C")
        .env("LC_MESSAGES", "C")
        .output()
        .expect("run quic-waypipe-gui duplicate binary");

    assert!(
        output.status.success(),
        "duplicate launch should exit 0, got {:?}, stderr: {}",
        output.status.code(),
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("already running"),
        "expected duplicate-instance message in stderr, got: {stderr}"
    );
    assert!(
        stderr.contains(&std::process::id().to_string()),
        "expected holding PID in stderr, got: {stderr}"
    );
}

#[test]
fn test_gui_show_error_dialog_mode_bypasses_instance_lock_and_exits_cleanly() {
    let dir = TempDirGuard::new("qwp-gui-errdlg-bin");
    let _guard = match acquire_single_instance(dir.path()).unwrap() {
        InstanceAcquireOutcome::Primary(g) => g,
        other => panic!("expected Primary lock, got {other:?}"),
    };

    let output = std::process::Command::new(env!("CARGO_BIN_EXE_quic-waypipe-gui"))
        .args([
            "--config-dir",
            dir.path().to_str().unwrap(),
            "--show-error-dialog",
            "--error-title",
            "Test Fatal Error",
            "--error-message",
            "Detailed failure description",
        ])
        .env("QWP_GUI_NO_DIALOG", "1")
        .output()
        .expect("run quic-waypipe-gui --show-error-dialog");

    assert!(
        output.status.success(),
        "error dialog mode should exit 0 even when instance lock is held, got {:?}, stderr: {}",
        output.status.code(),
        String::from_utf8_lossy(&output.stderr)
    );
}
