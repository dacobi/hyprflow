use serde::Deserialize;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};

// ── Hyprland data types ────────────────────────────────────────────────────
// These mirror the JSON shapes returned by `hyprctl -j`.
// Once crate::session is fully implemented they should be re-exported from
// there and these definitions removed (or aliased).

#[derive(Debug, Clone, Deserialize)]
pub struct HyprWorkspace {
    /// Hyprland 0.55+ omits `id` on special workspaces (e.g. `special:dockmin`).
    #[serde(default)]
    pub id: i32,
    #[serde(default)]
    pub name: String,
}

impl HyprWorkspace {
    /// Returns `true` when this workspace is a Hyprland special workspace
    /// (negative/omitted ID or `special:` name prefix).
    pub fn is_special(&self) -> bool {
        self.id <= 0 || self.name.starts_with("special:")
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct HyprClient {
    pub address: String,
    pub class: String,
    pub title: String,
    pub workspace: HyprWorkspace,
    pub monitor: i32,
    pub at: [i32; 2],
    pub size: [i32; 2],
    pub floating: bool,
    pub fullscreen: u8,
    #[serde(rename = "focusHistoryID")]
    pub focus_history_id: i32,
    pub pid: u32,
}

#[derive(Debug, Clone, Deserialize)]
pub struct HyprMonitor {
    pub id: i32,
    pub name: String,
    pub width: u32,
    pub height: u32,
    pub transform: u32,
}

// ── Error type ─────────────────────────────────────────────────────────────

#[derive(Debug, thiserror::Error)]
pub enum HyprctlError {
    #[error("hyprctl command failed: {0}")]
    CommandFailed(String),
    #[error("JSON parse error: {0}")]
    ParseError(#[from] serde_json::Error),
    #[error("IO error: {0}")]
    IoError(#[from] std::io::Error),
}

// ── Trait ──────────────────────────────────────────────────────────────────

pub trait HyprctlClient {
    fn get_clients(&self) -> Result<Vec<HyprClient>, HyprctlError>;
    fn get_monitors(&self) -> Result<Vec<HyprMonitor>, HyprctlError>;
    /// Dispatch a Hyprland command; `args` is the full argument string
    /// (e.g. `"workspace 2"`).
    fn dispatch(&self, args: &str) -> Result<(), HyprctlError>;
    /// Return the Hyprland version string (e.g. `"0.54.1"`).
    fn get_hyprland_version(&self) -> Result<String, HyprctlError>;
}

// ── Real implementation ────────────────────────────────────────────────────

/// Calls the real `hyprctl` binary via `std::process::Command`.
pub struct RealHyprctl;

static USE_LUA_DISPATCH: AtomicBool = AtomicBool::new(false);

fn format_cmd_error(cmd: &str, output: &std::process::Output) -> String {
    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    let detail = match (stderr.is_empty(), stdout.is_empty()) {
        (false, false) => format!("{stderr} | {stdout}"),
        (false, true) => stderr,
        (true, false) => stdout,
        (true, true) => format!("exit status {}", output.status),
    };
    format!("'{cmd}': {detail}")
}

fn is_lua_dispatch_error(output: &std::process::Output) -> bool {
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    stdout.contains("hl.dispatch")
        || stderr.contains("hl.dispatch")
        || stdout.contains("dispatch in lua")
        || stderr.contains("dispatch in lua")
}

fn lua_quote(s: &str) -> String {
    let escaped = s.replace('\\', "\\\\").replace('"', "\\\"");
    format!("\"{escaped}\"")
}

fn format_lua_workspace(ws: &str) -> String {
    if ws.parse::<i32>().is_ok() {
        ws.to_string()
    } else {
        lua_quote(ws)
    }
}

/// Translate legacy Hyprlang dispatcher strings (used by Hyprland <= 0.54) into
/// Hyprland 0.55+ Lua dispatcher expressions (`hl.dsp.*`).
pub fn legacy_to_lua_dispatch(args: &str) -> Option<String> {
    let (dispatcher, rest) = args.split_once(char::is_whitespace)?;
    let rest = rest.trim();

    match dispatcher {
        "movetoworkspacesilent" => {
            if let Some((ws, window)) = rest.split_once(',') {
                Some(format!(
                    "hl.dsp.window.move({{ workspace = {}, window = {}, follow = false }})",
                    format_lua_workspace(ws.trim()),
                    lua_quote(window.trim())
                ))
            } else {
                Some(format!(
                    "hl.dsp.window.move({{ workspace = {}, follow = false }})",
                    format_lua_workspace(rest)
                ))
            }
        }
        "togglefloating" => {
            if rest.is_empty() {
                Some("hl.dsp.window.float({ action = \"toggle\" })".to_string())
            } else {
                Some(format!(
                    "hl.dsp.window.float({{ action = \"toggle\", window = {} }})",
                    lua_quote(rest)
                ))
            }
        }
        "resizewindowpixel" => {
            let (geom, window) = rest.split_once(',')?;
            let tokens: Vec<&str> = geom.split_whitespace().collect();
            let (relative, x, y) = match tokens.as_slice() {
                ["exact", x, y] => (false, *x, *y),
                [x, y] => (true, *x, *y),
                _ => return None,
            };
            Some(format!(
                "hl.dsp.window.resize({{ x = {x}, y = {y}, relative = {relative}, window = {} }})",
                lua_quote(window.trim())
            ))
        }
        "movewindowpixel" => {
            let (geom, window) = rest.split_once(',')?;
            let tokens: Vec<&str> = geom.split_whitespace().collect();
            let (relative, x, y) = match tokens.as_slice() {
                ["exact", x, y] => (false, *x, *y),
                [x, y] => (true, *x, *y),
                _ => return None,
            };
            Some(format!(
                "hl.dsp.window.move({{ x = {x}, y = {y}, relative = {relative}, window = {} }})",
                lua_quote(window.trim())
            ))
        }
        "fullscreen" => {
            let mode = match rest {
                "1" => "maximized",
                _ => "fullscreen",
            };
            Some(format!(
                "hl.dsp.window.fullscreen({{ mode = \"{mode}\", action = \"toggle\" }})"
            ))
        }
        "focuswindow" => {
            if rest.is_empty() {
                None
            } else {
                Some(format!("hl.dsp.focus({{ window = {} }})", lua_quote(rest)))
            }
        }
        "layoutmsg" => {
            if rest.is_empty() {
                None
            } else {
                Some(format!("hl.dsp.layout({})", lua_quote(rest)))
            }
        }
        "moveworkspacetomonitor" => {
            let mut parts = rest.split_whitespace();
            let ws = parts.next()?;
            let mon = parts.next()?;
            Some(format!(
                "hl.dsp.workspace.move({{ workspace = {}, monitor = {} }})",
                format_lua_workspace(ws),
                lua_quote(mon)
            ))
        }
        _ => None,
    }
}

fn run_lua_dispatch(lua_expr: &str) -> Result<(), HyprctlError> {
    let output = Command::new("hyprctl")
        .arg("dispatch")
        .arg(lua_expr)
        .output()?;
    if !output.status.success() {
        return Err(HyprctlError::CommandFailed(format_cmd_error(
            &format!("hyprctl dispatch '{lua_expr}'"),
            &output,
        )));
    }
    Ok(())
}

fn split_dispatch_args(args: &str) -> Vec<&str> {
    if let Some((dispatcher, rest)) = args.split_once(char::is_whitespace) {
        let rest = rest.trim();
        if rest.is_empty() {
            vec![dispatcher]
        } else {
            vec![dispatcher, rest]
        }
    } else {
        vec![args]
    }
}

impl HyprctlClient for RealHyprctl {
    fn get_clients(&self) -> Result<Vec<HyprClient>, HyprctlError> {
        let output = Command::new("hyprctl").args(["clients", "-j"]).output()?;
        if !output.status.success() {
            return Err(HyprctlError::CommandFailed(format_cmd_error(
                "hyprctl clients -j",
                &output,
            )));
        }
        Ok(serde_json::from_slice(&output.stdout)?)
    }

    fn get_monitors(&self) -> Result<Vec<HyprMonitor>, HyprctlError> {
        let output = Command::new("hyprctl").args(["monitors", "-j"]).output()?;
        if !output.status.success() {
            return Err(HyprctlError::CommandFailed(format_cmd_error(
                "hyprctl monitors -j",
                &output,
            )));
        }
        Ok(serde_json::from_slice(&output.stdout)?)
    }

    fn dispatch(&self, args: &str) -> Result<(), HyprctlError> {
        if USE_LUA_DISPATCH.load(Ordering::Relaxed) {
            if let Some(lua_expr) = legacy_to_lua_dispatch(args) {
                return run_lua_dispatch(&lua_expr);
            }
        }

        let dispatch_args = split_dispatch_args(args);
        let output = Command::new("hyprctl")
            .arg("dispatch")
            .args(&dispatch_args)
            .output()?;
        if !output.status.success() {
            if is_lua_dispatch_error(&output) {
                if let Some(lua_expr) = legacy_to_lua_dispatch(args) {
                    USE_LUA_DISPATCH.store(true, Ordering::Relaxed);
                    return run_lua_dispatch(&lua_expr);
                }
            }
            return Err(HyprctlError::CommandFailed(format_cmd_error(
                &format!("hyprctl dispatch {args}"),
                &output,
            )));
        }
        Ok(())
    }

    fn get_hyprland_version(&self) -> Result<String, HyprctlError> {
        let output = Command::new("hyprctl").arg("version").output()?;
        if !output.status.success() {
            return Err(HyprctlError::CommandFailed(format_cmd_error(
                "hyprctl version",
                &output,
            )));
        }
        // Output format: "Hyprland 0.54.1 built from ..."
        let text = String::from_utf8_lossy(&output.stdout);
        Ok(text
            .split_whitespace()
            .nth(1)
            .unwrap_or("unknown")
            .to_string())
    }
}

// ── Tests ──────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    /// A test double that records every `dispatch` call and returns canned
    /// empty data for the query methods.
    struct MockHyprctl {
        dispatched: RefCell<Vec<String>>,
    }

    impl MockHyprctl {
        fn new() -> Self {
            Self {
                dispatched: RefCell::new(Vec::new()),
            }
        }

        fn dispatched_calls(&self) -> Vec<String> {
            self.dispatched.borrow().clone()
        }
    }

    impl HyprctlClient for MockHyprctl {
        fn get_clients(&self) -> Result<Vec<HyprClient>, HyprctlError> {
            Ok(vec![])
        }

        fn get_monitors(&self) -> Result<Vec<HyprMonitor>, HyprctlError> {
            Ok(vec![])
        }

        fn dispatch(&self, args: &str) -> Result<(), HyprctlError> {
            self.dispatched.borrow_mut().push(args.to_string());
            Ok(())
        }

        fn get_hyprland_version(&self) -> Result<String, HyprctlError> {
            Ok("0.0.0-mock".to_string())
        }
    }

    #[test]
    fn test_mock_records_dispatches() {
        let mock = MockHyprctl::new();

        mock.dispatch("workspace 1").unwrap();
        mock.dispatch("workspace 2").unwrap();
        mock.dispatch("movetoworkspace 3").unwrap();

        let calls = mock.dispatched_calls();
        assert_eq!(calls.len(), 3);
        assert_eq!(calls[0], "workspace 1");
        assert_eq!(calls[1], "workspace 2");
        assert_eq!(calls[2], "movetoworkspace 3");
    }

    #[test]
    fn test_mock_get_clients_returns_empty() {
        let mock = MockHyprctl::new();
        let clients = mock.get_clients().unwrap();
        assert!(clients.is_empty());
    }

    #[test]
    fn test_mock_get_monitors_returns_empty() {
        let mock = MockHyprctl::new();
        let monitors = mock.get_monitors().unwrap();
        assert!(monitors.is_empty());
    }

    #[test]
    fn test_mock_version_returns_sentinel() {
        let mock = MockHyprctl::new();
        let version = mock.get_hyprland_version().unwrap();
        assert_eq!(version, "0.0.0-mock");
    }

    #[test]
    fn test_dispatch_records_preserve_order() {
        let mock = MockHyprctl::new();
        let commands = ["exec kitty", "killactive", "togglefloating"];
        for cmd in &commands {
            mock.dispatch(cmd).unwrap();
        }
        let calls = mock.dispatched_calls();
        for (i, cmd) in commands.iter().enumerate() {
            assert_eq!(&calls[i], cmd);
        }
    }

    #[test]
    fn test_split_dispatch_args_keeps_payload_grouped() {
        assert_eq!(
            split_dispatch_args("resizewindowpixel exact 1669 1408,address:0x1234"),
            vec!["resizewindowpixel", "exact 1669 1408,address:0x1234"]
        );
        assert_eq!(
            split_dispatch_args("movetoworkspacesilent 21,address:0x1234"),
            vec!["movetoworkspacesilent", "21,address:0x1234"]
        );
        assert_eq!(split_dispatch_args("togglefloating"), vec!["togglefloating"]);
    }

    #[test]
    fn test_legacy_to_lua_dispatch_translations() {
        assert_eq!(
            legacy_to_lua_dispatch("movetoworkspacesilent 22,address:0x562bc0787dd0").as_deref(),
            Some(
                "hl.dsp.window.move({ workspace = 22, window = \"address:0x562bc0787dd0\", follow = false })"
            )
        );
        assert_eq!(
            legacy_to_lua_dispatch("movetoworkspacesilent special:magic,address:0xabc").as_deref(),
            Some(
                "hl.dsp.window.move({ workspace = \"special:magic\", window = \"address:0xabc\", follow = false })"
            )
        );
        assert_eq!(
            legacy_to_lua_dispatch("togglefloating address:0xabc").as_deref(),
            Some("hl.dsp.window.float({ action = \"toggle\", window = \"address:0xabc\" })")
        );
        assert_eq!(
            legacy_to_lua_dispatch("resizewindowpixel exact 800 600,address:0xabc").as_deref(),
            Some(
                "hl.dsp.window.resize({ x = 800, y = 600, relative = false, window = \"address:0xabc\" })"
            )
        );
        assert_eq!(
            legacy_to_lua_dispatch("movewindowpixel exact 100 200,address:0xabc").as_deref(),
            Some(
                "hl.dsp.window.move({ x = 100, y = 200, relative = false, window = \"address:0xabc\" })"
            )
        );
        assert_eq!(
            legacy_to_lua_dispatch("fullscreen 1").as_deref(),
            Some("hl.dsp.window.fullscreen({ mode = \"maximized\", action = \"toggle\" })")
        );
        assert_eq!(
            legacy_to_lua_dispatch("fullscreen 2").as_deref(),
            Some("hl.dsp.window.fullscreen({ mode = \"fullscreen\", action = \"toggle\" })")
        );
        assert_eq!(
            legacy_to_lua_dispatch("focuswindow address:0xabc").as_deref(),
            Some("hl.dsp.focus({ window = \"address:0xabc\" })")
        );
        assert_eq!(
            legacy_to_lua_dispatch("layoutmsg preselect r").as_deref(),
            Some("hl.dsp.layout(\"preselect r\")")
        );
        assert_eq!(
            legacy_to_lua_dispatch("layoutmsg splitratio 1.40 exact").as_deref(),
            Some("hl.dsp.layout(\"splitratio 1.40 exact\")")
        );
        assert_eq!(
            legacy_to_lua_dispatch("moveworkspacetomonitor 11 DP-3").as_deref(),
            Some("hl.dsp.workspace.move({ workspace = 11, monitor = \"DP-3\" })")
        );
    }

    #[test]
    fn test_deserialize_special_workspace_without_id() {
        // Hyprland 0.55+ omits `id` on special workspaces such as `special:dockmin`.
        let json = r#"[{
            "address": "0x55826b3ccd10",
            "at": [100, 200],
            "size": [800, 600],
            "workspace": {
                "address": "special:dockmin",
                "type": "special",
                "name": "special:dockmin"
            },
            "floating": false,
            "monitor": 2,
            "class": "org.gnome.Console",
            "title": "Console",
            "pid": 12345,
            "fullscreen": 0,
            "focusHistoryID": 4
        }]"#;
        let clients: Vec<HyprClient> =
            serde_json::from_str(json).expect("should parse special workspace without id");
        assert_eq!(clients.len(), 1);
        assert_eq!(clients[0].workspace.id, 0);
        assert_eq!(clients[0].workspace.name, "special:dockmin");
        assert!(clients[0].workspace.is_special());
    }
}
