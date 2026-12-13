use std::path::PathBuf;
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use clap::Parser;

use quic_waypipe_client::cli::ClientCli;
use quic_waypipe_client::client::resolve_client_opts;
use quic_waypipe_core::config::DeviceQuicOptions;
use quic_waypipe_core::control::{AudioMode, RemoteDesktopApp};
use quic_waypipe_core::profile::{CongestionAlgorithm, ProfilePreset};
use quic_waypipe_gui::device_manager::{
    AddDeviceRequest, DeviceManager, SshAuth, REMOTE_PROVISION_OK_MARKER,
};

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
fn test_client_binary_requires_device_flag() {
    let client_bin = PathBuf::from(env!("CARGO_BIN_EXE_quic-waypipe-client"));
    let output = Command::new(&client_bin)
        .args(["--", "true"])
        .output()
        .unwrap();
    assert!(
        !output.status.success(),
        "quic-waypipe-client must fail fast when --device is omitted"
    );
}

#[test]
fn test_client_cli_parses_without_subcommand_and_merges_device_options() {
    let dir = TempDirGuard::new("qwp-cli-test");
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

    let mut mgr = DeviceManager::load_or_init(cfg_dir.clone(), apps_dir).unwrap();
    let dev = mgr
        .add_device(
            AddDeviceRequest {
                name: "Test Host".to_string(),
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

    mgr.update_device_options(
        &dev.id,
        DeviceQuicOptions {
            profile: Some(ProfilePreset::Slow),
            bulk_threshold_kb: Some(128),
            single_stream: true,
            compress: Some("zstd=5".to_string()),
            video: Some("av1".to_string()),
            no_gpu: true,
            threads: Some(2),
            xwayland: false,
            audio: AudioMode::Opus,
            audio_mic: true,
            audio_bitrate_kbps: Some(64),
        },
        &PathBuf::from("/usr/local/bin/quic-waypipe-client"),
    )
    .unwrap();

    // Inherit all defaults from DeviceQuicOptions when CLI flags are omitted
    let cli = ClientCli::try_parse_from([
        "quic-waypipe-client",
        "--device",
        "Test Host",
        "--config-dir",
        cfg_dir.to_str().unwrap(),
        "--",
        "firefox",
    ])
    .unwrap();
    let opts = resolve_client_opts(cli).unwrap();
    assert_eq!(opts.connect.port(), 4433);
    assert_eq!(opts.profile, Some(ProfilePreset::Slow));
    assert_eq!(opts.bulk_threshold_kb, Some(128));
    assert_eq!(opts.compress.as_deref(), Some("zstd=5"));
    assert_eq!(opts.video.as_deref(), Some("av1"));
    assert!(opts.no_gpu);
    assert_eq!(opts.threads, Some(2));
    assert!(!opts.xwayland);
    assert!(opts.single_stream);
    assert_eq!(opts.audio, AudioMode::Opus);
    assert!(opts.audio_mic);
    assert_eq!(opts.audio_bitrate_kbps, Some(64));
    assert_eq!(opts.congestion, None);
    assert!(!opts.waypipe_debug);
    assert_eq!(opts.command, vec!["firefox"]);

    // Verify CLI override flags take precedence over device defaults in both directions
    let cli_override = ClientCli::try_parse_from([
        "quic-waypipe-client",
        "--device",
        &dev.id,
        "--config-dir",
        cfg_dir.to_str().unwrap(),
        "--profile",
        "lan",
        "--bulk-threshold-kb",
        "512",
        "--congestion",
        "cubic",
        "--compress",
        "none",
        "--gpu",
        "--multi-stream",
        "--xwayland",
        "--audio",
        "none",
        "--no-audio-mic",
        "--audio-bitrate-kbps",
        "36",
        "--waypipe-debug",
        "--threads",
        "4",
        "--",
        "xterm",
    ])
    .unwrap();
    let opts_override = resolve_client_opts(cli_override).unwrap();
    assert_eq!(opts_override.profile, Some(ProfilePreset::Lan));
    assert_eq!(opts_override.bulk_threshold_kb, Some(512));
    assert_eq!(opts_override.congestion, Some(CongestionAlgorithm::Cubic));
    assert!(opts_override.waypipe_debug);
    assert_eq!(opts_override.compress.as_deref(), Some("none"));
    assert!(!opts_override.no_gpu);
    assert!(!opts_override.single_stream);
    assert!(opts_override.xwayland);
    assert_eq!(opts_override.audio, AudioMode::None);
    assert!(!opts_override.audio_mic);
    assert_eq!(opts_override.audio_bitrate_kbps, Some(36));
    assert_eq!(opts_override.threads, Some(4));

    // Removed `--profile auto` and `--auto-adapt` / `--no-auto-adapt` flags must be rejected.
    assert!(ClientCli::try_parse_from([
        "quic-waypipe-client",
        "--device",
        &dev.id,
        "--profile",
        "auto",
        "--",
        "xterm",
    ])
    .is_err());
    assert!(ClientCli::try_parse_from([
        "quic-waypipe-client",
        "--device",
        &dev.id,
        "--auto-adapt",
        "--",
        "xterm",
    ])
    .is_err());

    // Populate cached_remote_apps and verify --app-id explicit vs command-matching resolution.
    mgr.set_cached_remote_apps(
        &dev.id,
        vec![
            RemoteDesktopApp {
                id: "org.mozilla.firefox.desktop".to_string(),
                name: "Firefox".to_string(),
                generic_name: None,
                comment: None,
                exec: "firefox %u".to_string(),
                command_args: vec!["firefox".to_string()],
                icon: None,
                categories: vec![],
                terminal: false,
                startup_wm_class: None,
            },
            RemoteDesktopApp {
                id: "xterm.desktop".to_string(),
                name: "XTerm".to_string(),
                generic_name: None,
                comment: None,
                exec: "xterm".to_string(),
                command_args: vec!["xterm".to_string()],
                icon: None,
                categories: vec![],
                terminal: false,
                startup_wm_class: None,
            },
        ],
    )
    .unwrap();

    // 1. Explicit --app-id overrides command matching.
    let cli_explicit_app = ClientCli::try_parse_from([
        "quic-waypipe-client",
        "--device",
        &dev.id,
        "--config-dir",
        cfg_dir.to_str().unwrap(),
        "--app-id",
        "org.mozilla.firefox.desktop",
        "--",
        "firefox",
        "--private-window",
    ])
    .unwrap();
    let opts_explicit = resolve_client_opts(cli_explicit_app).unwrap();
    let ctx_explicit = opts_explicit.diagnostics_ctx.unwrap();
    assert_eq!(
        ctx_explicit.app_id.as_deref(),
        Some("org.mozilla.firefox.desktop")
    );
    assert_eq!(ctx_explicit.app_name, "Firefox");

    // 2. Omitted --app-id resolves via cached_remote_apps command match.
    let cli_inferred_app = ClientCli::try_parse_from([
        "quic-waypipe-client",
        "--device",
        &dev.id,
        "--config-dir",
        cfg_dir.to_str().unwrap(),
        "--",
        "firefox",
    ])
    .unwrap();
    let opts_inferred = resolve_client_opts(cli_inferred_app).unwrap();
    let ctx_inferred = opts_inferred.diagnostics_ctx.unwrap();
    assert_eq!(
        ctx_inferred.app_id.as_deref(),
        Some("org.mozilla.firefox.desktop")
    );
    assert_eq!(ctx_inferred.app_name, "Firefox");

    // 3. Unknown command leaves app_id = None while falling back to executable name.
    let cli_unknown_app = ClientCli::try_parse_from([
        "quic-waypipe-client",
        "--device",
        &dev.id,
        "--config-dir",
        cfg_dir.to_str().unwrap(),
        "--",
        "/usr/bin/custom-viewer",
    ])
    .unwrap();
    let opts_unknown = resolve_client_opts(cli_unknown_app).unwrap();
    let ctx_unknown = opts_unknown.diagnostics_ctx.unwrap();
    assert_eq!(ctx_unknown.app_id, None);
    assert_eq!(ctx_unknown.app_name, "custom-viewer");

    // 4. Unknown explicit --app-id is rejected (app_id = None) so stale/arbitrary IDs do not persist.
    let cli_unknown_id = ClientCli::try_parse_from([
        "quic-waypipe-client",
        "--device",
        &dev.id,
        "--config-dir",
        cfg_dir.to_str().unwrap(),
        "--app-id",
        "unknown.desktop",
        "--",
        "firefox",
    ])
    .unwrap();
    let opts_unknown_id = resolve_client_opts(cli_unknown_id).unwrap();
    let ctx_unknown_id = opts_unknown_id.diagnostics_ctx.unwrap();
    assert_eq!(ctx_unknown_id.app_id, None);
    assert_eq!(ctx_unknown_id.app_name, "firefox");
}
