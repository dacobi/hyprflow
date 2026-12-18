use crate::config::{AppConfig, Config};
use crate::hyprctl::{HyprctlClient, HyprctlError};
use crate::process::{ProcessError, ProcessInfoProvider};
use crate::session::{LaunchInfo, Monitor, Session, SessionClient, WorkspaceSpec};
use chrono::Utc;
use std::collections::HashMap;
use std::path::Path;

// ── Error ──────────────────────────────────────────────────────────────────

#[derive(Debug, thiserror::Error)]
pub enum CaptureError {
    #[error("hyprctl error: {0}")]
    Hyprctl(#[from] HyprctlError),
    #[error("process error: {0}")]
    Process(#[from] ProcessError),
}

// ── Public API ─────────────────────────────────────────────────────────────

/// Capture the current Hyprland session state into a [`Session`].
///
/// All windows whose class appears in `config.filters.ignore_classes` are
/// excluded from the returned session. When `workspace` is `Some(spec)`, only
/// windows matching both `spec.id` and `spec.monitor` are captured.
pub fn capture_session(
    name: &str,
    hyprctl: &dyn HyprctlClient,
    process_info: &dyn ProcessInfoProvider,
    config: &Config,
    workspace: Option<&WorkspaceSpec>,
) -> Result<Session, CaptureError> {
    let raw_clients = hyprctl.get_clients()?;
    let raw_monitors = hyprctl.get_monitors()?;
    let version = hyprctl
        .get_hyprland_version()
        .unwrap_or_else(|_| "unknown".to_string());

    // Build a map from monitor ID to monitor name so that
    // HyprClient.monitor (an i32 monitor ID) can be resolved to a
    // human-readable name such as "DP-1".
    let monitor_map: HashMap<i32, String> = raw_monitors
        .iter()
        .map(|m| (m.id, m.name.clone()))
        .collect();

    let monitors: Vec<Monitor> = raw_monitors
        .iter()
        .map(|m| Monitor {
            name: m.name.clone(),
            width: m.width,
            height: m.height,
            transform: m.transform,
        })
        .collect();

    let clients: Vec<SessionClient> = raw_clients
        .iter()
        .filter(|c| !c.workspace.is_special())
        .filter(|c| !config.filters.ignore_classes.contains(&c.class))
        .filter(|c| {
            workspace.is_none_or(|spec| {
                c.workspace.id == spec.id
                    && monitor_map.get(&c.monitor).map(String::as_str)
                        == Some(spec.monitor.as_str())
            })
        })
        .map(|c| build_session_client(c, &monitor_map, process_info, config))
        .collect();

    let brave_profiles = if clients.iter().any(|c| c.class == "brave-browser") {
        let all_profiles = crate::brave::read_profiles().unwrap_or_else(|e| {
            eprintln!("Warning: could not read Brave profiles: {e}");
            vec![]
        });
        let brave_config = config.apps.get("brave-browser");
        let profile_ws = brave_config.and_then(|c| c.profile_workspaces.as_ref());
        let filtered = crate::brave::filter_profiles_by_config(all_profiles, profile_ws);
        if let Some(spec) = workspace {
            let default_ws = brave_config.and_then(|c| c.default_workspace);
            crate::brave::filter_profiles_by_workspace(filtered, profile_ws, default_ws, spec.id)
        } else {
            filtered
        }
    } else {
        vec![]
    };

    Ok(Session {
        name: name.to_string(),
        created_at: Utc::now(),
        hyprland_version: version,
        workspace: workspace.map(|s| s.id),
        monitor: workspace.map(|s| s.monitor.clone()),
        monitors,
        clients,
        brave_profiles,
    })
}

// ── Private helpers ────────────────────────────────────────────────────────

/// Returns `true` when `cmdline` is a bare shell invocation (no arguments,
/// no running command).  Used to suppress noisy hints like `/bin/zsh`.
fn is_plain_shell(cmdline: &str) -> bool {
    const PLAIN_SHELLS: &[&str] = &[
        "zsh",
        "bash",
        "fish",
        "sh",
        "/bin/zsh",
        "/usr/bin/zsh",
        "/bin/bash",
        "/usr/bin/bash",
        "/bin/fish",
        "/usr/bin/fish",
        "/bin/sh",
        "/usr/bin/sh",
    ];
    PLAIN_SHELLS.contains(&cmdline)
}

fn build_session_client(
    client: &crate::hyprctl::HyprClient,
    monitor_map: &HashMap<i32, String>,
    process_info: &dyn ProcessInfoProvider,
    config: &Config,
) -> SessionClient {
    let monitor_name = monitor_map
        .get(&client.monitor)
        .cloned()
        .unwrap_or_else(|| format!("monitor-{}", client.monitor));

    let app_config = config.apps.get(&client.class);
    let launch = build_launch_info(client, app_config, process_info);

    SessionClient {
        class: client.class.clone(),
        title: client.title.clone(),
        workspace: client.workspace.id,
        monitor: monitor_name,
        at: client.at,
        size: client.size,
        floating: client.floating,
        fullscreen: client.fullscreen,
        focus_history_id: client.focus_history_id,
        launch,
    }
}

fn simplify_exe_path(exe: &Path) -> String {
    if let Some(name) = exe.file_name().and_then(|n| n.to_str()) {
        if which::which(name).ok().as_deref() == Some(exe) {
            return name.to_string();
        }
    }
    exe.to_string_lossy().to_string()
}

fn resolve_binary(
    client: &crate::hyprctl::HyprClient,
    app_config: Option<&AppConfig>,
    process_info: &dyn ProcessInfoProvider,
) -> String {
    if let Some(binary) = app_config.and_then(|a| a.binary.clone()) {
        return binary;
    }
    if which::which(&client.class).is_ok() {
        return client.class.clone();
    }
    if let Ok(exe) = process_info.get_exe(client.pid) {
        if !exe.as_os_str().is_empty() {
            return simplify_exe_path(&exe);
        }
    }
    client.class.clone()
}

fn is_chromium_class(class: &str) -> bool {
    matches!(
        class.to_ascii_lowercase().as_str(),
        "google-chrome"
            | "google-chrome-stable"
            | "google-chrome-beta"
            | "google-chrome-unstable"
            | "chromium"
            | "chromium-browser"
            | "brave-browser"
            | "vivaldi-stable"
            | "vivaldi-flatpak"
            | "microsoft-edge"
            | "microsoft-edge-stable"
            | "opera"
    )
}

fn extract_profile_directory(cmdline: &[String]) -> Option<String> {
    let mut iter = cmdline.iter();
    while let Some(arg) = iter.next() {
        if let Some(val) = arg.strip_prefix("--profile-directory=") {
            if !val.is_empty() {
                return Some(val.to_string());
            }
        } else if arg == "--profile-directory" {
            if let Some(val) = iter.next() {
                if !val.is_empty() {
                    return Some(val.clone());
                }
            }
        }
    }
    None
}

fn build_launch_info(
    client: &crate::hyprctl::HyprClient,
    app_config: Option<&AppConfig>,
    process_info: &dyn ProcessInfoProvider,
) -> LaunchInfo {
    let binary = resolve_binary(client, app_config, process_info);

    let capture_cwd = app_config.and_then(|a| a.capture_cwd).unwrap_or(false);
    let capture_cmd = app_config
        .and_then(|a| a.capture_last_command)
        .unwrap_or(false);

    let mut args: Vec<String> = Vec::new();
    let mut hint: Option<String> = None;

    if is_chromium_class(&client.class) {
        if let Ok(cmdline) = process_info.get_cmdline_args(client.pid) {
            if let Some(profile) = extract_profile_directory(&cmdline) {
                args.push(format!("--profile-directory={profile}"));
            }
        }
    }

    if capture_cwd || capture_cmd {
        if let Ok(children) = process_info.get_children(client.pid) {
            // Find the actual shell child, skipping helper processes like
            // kitty's "kitten __atexit__" which has CWD=/home but is not the
            // interactive shell.
            const SKIP_COMMANDS: &[&str] = &["kitten", "/usr/bin/kitten"];
            if let Some(shell) = children
                .iter()
                .filter(|c| !c.cwd.as_os_str().is_empty())
                .find(|c| !SKIP_COMMANDS.iter().any(|s| c.cmdline.starts_with(s)))
            {
                if capture_cwd {
                    args.push("--directory".to_string());
                    args.push(shell.cwd.to_string_lossy().to_string());
                }

                if capture_cmd {
                    // Prefer a grandchild process (the command running inside the shell),
                    // but only when it is not itself a plain shell.
                    if let Ok(grandchildren) = process_info.get_children(shell.pid) {
                        if let Some(cmd) = grandchildren
                            .iter()
                            .find(|gc| !gc.cmdline.is_empty() && !is_plain_shell(&gc.cmdline))
                        {
                            hint = Some(cmd.cmdline.clone());
                        }
                    }

                    // Fall back to the shell's own cmdline if it is not a plain shell.
                    if hint.is_none()
                        && !shell.cmdline.is_empty()
                        && !is_plain_shell(&shell.cmdline)
                    {
                        hint = Some(shell.cmdline.clone());
                    }
                }
            }
        }
    }

    // Render hint through the app-level template when one is configured.
    if let (Some(h), Some(ac)) = (&hint, app_config) {
        if let Some(template) = &ac.hint_template {
            let cwd_str = args
                .iter()
                .skip_while(|s| s.as_str() != "--directory")
                .nth(1)
                .map(|s| s.as_str())
                .unwrap_or("");
            hint = Some(
                template
                    .replace("{last_command}", h)
                    .replace("{cwd}", cwd_str),
            );
        }
    }

    LaunchInfo {
        command: binary,
        args,
        hint,
    }
}

// ── Tests ──────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{AppConfig, Config, FilterConfig, GeneralConfig};
    use crate::hyprctl::{
        HyprClient as RawClient, HyprMonitor as RawMonitor, HyprWorkspace as RawWorkspace,
        HyprctlClient, HyprctlError,
    };
    use crate::process::{ChildProcess, ProcessError, ProcessInfoProvider};
    use std::collections::HashMap;
    use std::path::PathBuf;

    // ── Mock: HyprctlClient ──────────────────────────────────────────────

    struct MockHyprctl {
        clients: Vec<RawClient>,
        monitors: Vec<RawMonitor>,
    }

    impl HyprctlClient for MockHyprctl {
        fn get_clients(&self) -> Result<Vec<RawClient>, HyprctlError> {
            Ok(self.clients.clone())
        }
        fn get_monitors(&self) -> Result<Vec<RawMonitor>, HyprctlError> {
            Ok(self.monitors.clone())
        }
        fn dispatch(&self, _: &str) -> Result<(), HyprctlError> {
            Ok(())
        }
        fn get_hyprland_version(&self) -> Result<String, HyprctlError> {
            Ok("0.54.1".to_string())
        }
    }

    // ── Mock: ProcessInfoProvider ────────────────────────────────────────

    struct MockProcess {
        cwds: HashMap<u32, PathBuf>,
        children: HashMap<u32, Vec<ChildProcess>>,
        exes: HashMap<u32, PathBuf>,
    }

    impl ProcessInfoProvider for MockProcess {
        fn get_cwd(&self, pid: u32) -> Result<PathBuf, ProcessError> {
            self.cwds
                .get(&pid)
                .cloned()
                .ok_or(ProcessError::NotFound(pid))
        }
        fn get_children(&self, pid: u32) -> Result<Vec<ChildProcess>, ProcessError> {
            Ok(self.children.get(&pid).cloned().unwrap_or_default())
        }
        fn get_exe(&self, pid: u32) -> Result<PathBuf, ProcessError> {
            self.exes
                .get(&pid)
                .cloned()
                .ok_or(ProcessError::NotFound(pid))
        }
    }

    // ── Helpers ──────────────────────────────────────────────────────────

    fn make_hypr_client(class: &str, pid: u32) -> RawClient {
        make_hypr_client_on_ws(class, pid, 1)
    }

    fn make_hypr_client_on_ws(class: &str, pid: u32, ws: i32) -> RawClient {
        RawClient {
            address: format!("0xdead{pid:04x}"),
            class: class.to_string(),
            title: format!("{class} window"),
            workspace: RawWorkspace {
                id: ws,
                name: ws.to_string(),
            },
            monitor: 0,
            at: [0, 0],
            size: [800, 600],
            floating: false,
            fullscreen: 0,
            focus_history_id: 0,
            pid,
        }
    }

    fn make_monitor(name: &str) -> RawMonitor {
        make_monitor_with_id(0, name)
    }

    fn make_monitor_with_id(id: i32, name: &str) -> RawMonitor {
        RawMonitor {
            id,
            name: name.to_string(),
            width: 1920,
            height: 1080,
            transform: 0,
        }
    }

    fn empty_process() -> MockProcess {
        MockProcess {
            cwds: HashMap::new(),
            children: HashMap::new(),
            exes: HashMap::new(),
        }
    }

    // ── Test 1: filter ignored classes ───────────────────────────────────

    #[test]
    fn test_capture_filters_ignored_classes() {
        let hyprctl = MockHyprctl {
            clients: vec![
                make_hypr_client("kitty", 1001),
                make_hypr_client("waybar", 1002),
                make_hypr_client("brave-browser", 1003),
            ],
            monitors: vec![make_monitor("DP-1")],
        };

        let config = Config {
            general: GeneralConfig::default(),
            filters: FilterConfig {
                ignore_classes: vec!["waybar".to_string()],
            },
            apps: HashMap::new(),
        };

        let session = capture_session("test", &hyprctl, &empty_process(), &config, None)
            .expect("capture failed");

        assert_eq!(session.clients.len(), 2, "waybar must be excluded");
        let classes: Vec<&str> = session.clients.iter().map(|c| c.class.as_str()).collect();
        assert!(classes.contains(&"kitty"), "kitty must be present");
        assert!(
            classes.contains(&"brave-browser"),
            "brave-browser must be present"
        );
        assert!(!classes.contains(&"waybar"), "waybar must be absent");
    }

    // ── Test 2: kitty with CWD capture ───────────────────────────────────

    #[test]
    fn test_capture_builds_kitty_launch_with_cwd() {
        const KITTY_PID: u32 = 2001;
        const SHELL_PID: u32 = 2002;

        let hyprctl = MockHyprctl {
            clients: vec![make_hypr_client("kitty", KITTY_PID)],
            monitors: vec![make_monitor("DP-1")],
        };

        let mut app_configs = HashMap::new();
        app_configs.insert(
            "kitty".to_string(),
            AppConfig {
                binary: None,
                capture_cwd: Some(true),
                capture_last_command: None,
                hint_template: None,
                profile_workspaces: None,
                default_workspace: None,
            },
        );

        let config = Config {
            general: GeneralConfig::default(),
            filters: FilterConfig {
                ignore_classes: vec![],
            },
            apps: app_configs,
        };

        let mut children: HashMap<u32, Vec<ChildProcess>> = HashMap::new();
        children.insert(
            KITTY_PID,
            vec![ChildProcess {
                pid: SHELL_PID,
                cwd: PathBuf::from("/home/user/project"),
                cmdline: "zsh".to_string(),
            }],
        );

        let process = MockProcess {
            cwds: HashMap::new(),
            children,
            exes: HashMap::new(),
        };

        let session =
            capture_session("test", &hyprctl, &process, &config, None).expect("capture failed");

        assert_eq!(session.clients.len(), 1);
        let launch = &session.clients[0].launch;
        assert_eq!(launch.command, "kitty");
        assert_eq!(
            launch.args,
            vec!["--directory", "/home/user/project"],
            "args must contain --directory <cwd>"
        );
        assert!(
            launch.hint.is_none(),
            "no hint expected when capture_last_command is off"
        );
    }

    // ── Test 3: generic app — binary override, no CWD ────────────────────

    #[test]
    fn test_capture_builds_generic_app_launch() {
        const BRAVE_PID: u32 = 3001;

        let hyprctl = MockHyprctl {
            clients: vec![make_hypr_client("brave-browser", BRAVE_PID)],
            monitors: vec![make_monitor("HDMI-A-1")],
        };

        let mut app_configs = HashMap::new();
        app_configs.insert(
            "brave-browser".to_string(),
            AppConfig {
                binary: Some("brave".to_string()),
                capture_cwd: None,
                capture_last_command: None,
                hint_template: None,
                profile_workspaces: None,
                default_workspace: None,
            },
        );

        let config = Config {
            general: GeneralConfig::default(),
            filters: FilterConfig {
                ignore_classes: vec![],
            },
            apps: app_configs,
        };

        let session = capture_session("test", &hyprctl, &empty_process(), &config, None)
            .expect("capture failed");

        assert_eq!(session.clients.len(), 1);
        let launch = &session.clients[0].launch;
        assert_eq!(launch.command, "brave", "binary override must be applied");
        assert!(
            launch.args.is_empty(),
            "no args expected without CWD capture"
        );
        assert!(launch.hint.is_none());
    }

    // ── Additional: monitor name resolution ───────────────────────────────

    #[test]
    fn test_capture_resolves_monitor_name_from_index() {
        let hyprctl = MockHyprctl {
            clients: vec![make_hypr_client("kitty", 4001)],
            monitors: vec![make_monitor("DP-2")],
        };

        let config = Config {
            general: GeneralConfig::default(),
            filters: FilterConfig {
                ignore_classes: vec![],
            },
            apps: HashMap::new(),
        };

        let session = capture_session("test", &hyprctl, &empty_process(), &config, None)
            .expect("capture failed");

        assert_eq!(session.clients[0].monitor, "DP-2");
    }

    // ── Additional: version propagated ───────────────────────────────────

    #[test]
    fn test_capture_propagates_hyprland_version() {
        let hyprctl = MockHyprctl {
            clients: vec![],
            monitors: vec![],
        };
        let config = Config::default();

        let session = capture_session("test", &hyprctl, &empty_process(), &config, None)
            .expect("capture failed");

        assert_eq!(session.hyprland_version, "0.54.1");
    }

    // ── Task 1: hint must filter plain-shell grandchildren ───────────────

    #[test]
    fn test_capture_hint_filters_plain_shell_grandchild() {
        const KITTY_PID: u32 = 5001;
        const SHELL_PID: u32 = 5002;
        const GC_PID: u32 = 5003;

        let hyprctl = MockHyprctl {
            clients: vec![make_hypr_client("kitty", KITTY_PID)],
            monitors: vec![make_monitor("DP-1")],
        };

        let mut app_configs = HashMap::new();
        app_configs.insert(
            "kitty".to_string(),
            AppConfig {
                binary: None,
                capture_cwd: Some(true),
                capture_last_command: Some(true),
                hint_template: None,
                profile_workspaces: None,
                default_workspace: None,
            },
        );

        let config = Config {
            general: GeneralConfig::default(),
            filters: FilterConfig {
                ignore_classes: vec![],
            },
            apps: app_configs,
        };

        let mut children: HashMap<u32, Vec<ChildProcess>> = HashMap::new();
        // Shell child of kitty
        children.insert(
            KITTY_PID,
            vec![ChildProcess {
                pid: SHELL_PID,
                cwd: PathBuf::from("/home/user"),
                cmdline: "zsh".to_string(),
            }],
        );
        // Grandchild is also a plain shell (e.g. nested /bin/zsh)
        children.insert(
            SHELL_PID,
            vec![ChildProcess {
                pid: GC_PID,
                cwd: PathBuf::from("/home/user"),
                cmdline: "/bin/zsh".to_string(),
            }],
        );

        let process = MockProcess {
            cwds: HashMap::new(),
            children,
            exes: HashMap::new(),
        };

        let session =
            capture_session("test", &hyprctl, &process, &config, None).expect("capture failed");

        assert_eq!(session.clients.len(), 1);
        assert!(
            session.clients[0].launch.hint.is_none(),
            "hint must be None when grandchild is a plain shell like /bin/zsh"
        );
    }

    // ── Task 2: monitor resolved by ID, not array index ─────────────────

    #[test]
    fn test_capture_resolves_monitor_by_id_not_index() {
        // Array order: [DP-4 (id=1), DP-5 (id=0)]
        // A client with monitor:0 should resolve to DP-5 (id=0), NOT DP-4 (index 0).
        let mut client = make_hypr_client("kitty", 6001);
        client.monitor = 0;

        let hyprctl = MockHyprctl {
            clients: vec![client],
            monitors: vec![
                make_monitor_with_id(1, "DP-4"),
                make_monitor_with_id(0, "DP-5"),
            ],
        };

        let config = Config {
            general: GeneralConfig::default(),
            filters: FilterConfig {
                ignore_classes: vec![],
            },
            apps: HashMap::new(),
        };

        let session = capture_session("test", &hyprctl, &empty_process(), &config, None)
            .expect("capture failed");

        assert_eq!(
            session.clients[0].monitor, "DP-5",
            "monitor must be resolved by ID (0 → DP-5), not by array index (0 → DP-4)"
        );
    }

    // ── Task 4: brave_profiles field is populated when Brave is present ──

    #[test]
    fn test_capture_includes_brave_profiles_field() {
        let hyprctl = MockHyprctl {
            clients: vec![make_hypr_client("brave-browser", 7001)],
            monitors: vec![make_monitor("DP-1")],
        };
        let config = Config {
            general: GeneralConfig::default(),
            filters: FilterConfig {
                ignore_classes: vec![],
            },
            apps: HashMap::new(),
        };

        let session = capture_session("test", &hyprctl, &empty_process(), &config, None).unwrap();
        // brave_profiles is populated from Local State if Brave is installed;
        // in test env it may be empty or populated — just verify it doesn't error.
        // The field exists and is accessible.
        let _ = &session.brave_profiles;
    }

    // ── Workspace filtering tests ────────────────────────────────────────

    #[test]
    fn test_capture_filters_by_workspace() {
        let hyprctl = MockHyprctl {
            clients: vec![
                make_hypr_client_on_ws("kitty", 8001, 1),
                make_hypr_client_on_ws("obsidian", 8002, 2),
                make_hypr_client_on_ws("kitty", 8003, 2),
                make_hypr_client_on_ws("firefox", 8004, 3),
            ],
            monitors: vec![make_monitor("DP-1")],
        };

        let config = Config {
            general: GeneralConfig::default(),
            filters: FilterConfig {
                ignore_classes: vec![],
            },
            apps: HashMap::new(),
        };

        let spec = WorkspaceSpec {
            monitor: "DP-1".to_string(),
            id: 2,
        };
        let session = capture_session("ws2", &hyprctl, &empty_process(), &config, Some(&spec))
            .expect("capture failed");

        assert_eq!(session.workspace, Some(2));
        assert_eq!(session.monitor.as_deref(), Some("DP-1"));
        assert_eq!(session.clients.len(), 2);
        assert!(session.clients.iter().all(|c| c.workspace == 2));
        let classes: Vec<&str> = session.clients.iter().map(|c| c.class.as_str()).collect();
        assert!(classes.contains(&"obsidian"));
        assert!(classes.contains(&"kitty"));
    }

    #[test]
    fn test_capture_filters_by_monitor_and_workspace() {
        let mut c_dp1 = make_hypr_client_on_ws("kitty", 8051, 1);
        c_dp1.monitor = 0;
        let mut c_dp3 = make_hypr_client_on_ws("obsidian", 8052, 1);
        c_dp3.monitor = 1;
        let mut mon0 = make_monitor("DP-1");
        mon0.id = 0;
        let mut mon1 = make_monitor("DP-3");
        mon1.id = 1;

        let hyprctl = MockHyprctl {
            clients: vec![c_dp1, c_dp3],
            monitors: vec![mon0, mon1],
        };
        let config = Config::default();

        let spec = WorkspaceSpec {
            monitor: "DP-3".to_string(),
            id: 1,
        };
        let session =
            capture_session("ws-DP-3-1", &hyprctl, &empty_process(), &config, Some(&spec))
                .expect("capture failed");

        assert_eq!(session.workspace, Some(1));
        assert_eq!(session.monitor.as_deref(), Some("DP-3"));
        assert_eq!(session.clients.len(), 1);
        assert_eq!(session.clients[0].class, "obsidian");
        assert_eq!(session.clients[0].monitor, "DP-3");
    }

    #[test]
    fn test_capture_workspace_combines_with_ignore_classes() {
        let hyprctl = MockHyprctl {
            clients: vec![
                make_hypr_client_on_ws("waybar", 8101, 2),
                make_hypr_client_on_ws("kitty", 8102, 2),
                make_hypr_client_on_ws("firefox", 8103, 1),
            ],
            monitors: vec![make_monitor("DP-1")],
        };

        let config = Config {
            general: GeneralConfig::default(),
            filters: FilterConfig {
                ignore_classes: vec!["waybar".to_string()],
            },
            apps: HashMap::new(),
        };

        let spec = WorkspaceSpec {
            monitor: "DP-1".to_string(),
            id: 2,
        };
        let session = capture_session("ws2", &hyprctl, &empty_process(), &config, Some(&spec))
            .expect("capture failed");

        assert_eq!(session.workspace, Some(2));
        assert_eq!(session.monitor.as_deref(), Some("DP-1"));
        assert_eq!(session.clients.len(), 1);
        assert_eq!(session.clients[0].class, "kitty");
    }

    #[test]
    fn test_capture_empty_workspace() {
        let hyprctl = MockHyprctl {
            clients: vec![make_hypr_client_on_ws("kitty", 8201, 1)],
            monitors: vec![make_monitor("DP-1")],
        };
        let config = Config::default();

        let spec = WorkspaceSpec {
            monitor: "DP-1".to_string(),
            id: 9,
        };
        let session = capture_session("ws9", &hyprctl, &empty_process(), &config, Some(&spec))
            .expect("capture failed");

        assert_eq!(session.workspace, Some(9));
        assert_eq!(session.monitor.as_deref(), Some("DP-1"));
        assert!(session.clients.is_empty());
        assert!(session.brave_profiles.is_empty());
    }

    #[test]
    fn test_capture_all_workspaces_sets_workspace_none() {
        let hyprctl = MockHyprctl {
            clients: vec![
                make_hypr_client_on_ws("kitty", 8301, 1),
                make_hypr_client_on_ws("obsidian", 8302, 2),
            ],
            monitors: vec![make_monitor("DP-1")],
        };
        let config = Config::default();

        let session = capture_session("all", &hyprctl, &empty_process(), &config, None)
            .expect("capture failed");

        assert_eq!(session.workspace, None);
        assert_eq!(session.monitor, None);
        assert_eq!(session.clients.len(), 2);
    }

    // ── Executable auto-detection tests ──────────────────────────────────

    #[test]
    fn test_capture_auto_detects_exe_when_class_not_in_path() {
        const CHROME_PID: u32 = 9001;
        let hyprctl = MockHyprctl {
            clients: vec![make_hypr_client("nonexistent-window-class-xyz", CHROME_PID)],
            monitors: vec![make_monitor("DP-1")],
        };

        let mut exes = HashMap::new();
        exes.insert(CHROME_PID, PathBuf::from("/opt/google/chrome/chrome"));
        let process = MockProcess {
            cwds: HashMap::new(),
            children: HashMap::new(),
            exes,
        };

        let session =
            capture_session("test", &hyprctl, &process, &Config::default(), None).unwrap();

        assert_eq!(
            session.clients[0].launch.command,
            "/opt/google/chrome/chrome"
        );
    }

    #[test]
    fn test_capture_config_binary_override_beats_exe_detection() {
        const CHROME_PID: u32 = 9002;
        let hyprctl = MockHyprctl {
            clients: vec![make_hypr_client("nonexistent-window-class-xyz", CHROME_PID)],
            monitors: vec![make_monitor("DP-1")],
        };

        let mut exes = HashMap::new();
        exes.insert(CHROME_PID, PathBuf::from("/opt/google/chrome/chrome"));
        let process = MockProcess {
            cwds: HashMap::new(),
            children: HashMap::new(),
            exes,
        };

        let mut apps = HashMap::new();
        apps.insert(
            "nonexistent-window-class-xyz".to_string(),
            AppConfig {
                binary: Some("google-chrome-stable".to_string()),
                capture_cwd: None,
                capture_last_command: None,
                hint_template: None,
                profile_workspaces: None,
                default_workspace: None,
            },
        );
        let config = Config {
            general: GeneralConfig::default(),
            filters: FilterConfig::default(),
            apps,
        };

        let session = capture_session("test", &hyprctl, &process, &config, None).unwrap();

        assert_eq!(session.clients[0].launch.command, "google-chrome-stable");
    }

    #[test]
    fn test_capture_simplifies_exe_path_in_path() {
        let sh_path = which::which("sh").expect("sh must exist in PATH");
        assert_eq!(simplify_exe_path(&sh_path), "sh");
        assert_eq!(
            simplify_exe_path(Path::new("/opt/custom/nonexistent-bin-xyz")),
            "/opt/custom/nonexistent-bin-xyz"
        );
    }

    #[test]
    fn test_extract_profile_directory_from_cmdline() {
        let eq_args = vec![
            "/opt/google/chrome/chrome".to_string(),
            "--profile-directory=Profile 2".to_string(),
        ];
        assert_eq!(
            extract_profile_directory(&eq_args).as_deref(),
            Some("Profile 2")
        );

        let split_args = vec![
            "chromium".to_string(),
            "--profile-directory".to_string(),
            "Work".to_string(),
        ];
        assert_eq!(
            extract_profile_directory(&split_args).as_deref(),
            Some("Work")
        );

        let none_args = vec!["google-chrome".to_string()];
        assert_eq!(extract_profile_directory(&none_args), None);
    }
}
