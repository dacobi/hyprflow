use crate::config::Config;
use crate::hyprctl::{HyprctlClient, HyprctlError};
use crate::session::{Session, SessionClient, WorkspaceSpec};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

// ── Error ───────────────────────────────────────────────────────────────────

#[derive(Debug, thiserror::Error)]
pub enum RestoreError {
    #[error("hyprctl error: {0}")]
    Hyprctl(#[from] HyprctlError),
    #[error("no session found")]
    NoSession,
}

// ── Report ──────────────────────────────────────────────────────────────────

#[derive(Debug, Default)]
pub struct RestoreReport {
    pub restored: usize,
    pub skipped: usize,
    pub failed: usize,
    pub details: Vec<String>,
}

// ── Public entry point ───────────────────────────────────────────────────────

/// Restore a saved [`Session`] by launching every client and positioning
/// its window via `hyprctl dispatch`.
///
/// When `target_workspace` is `Some(spec)`, every restored client is remapped
/// onto `spec.id` and bound to `spec.monitor` (handling monitor-index changes
/// across boots). When `dry_run` is `true` no processes are spawned and no
/// dispatches are sent; the `details` field of the returned report lists what
/// *would* have been executed.
pub fn restore_session(
    session: &Session,
    hyprctl: &dyn HyprctlClient,
    config: &Config,
    dry_run: bool,
    verbose: bool,
    target_workspace: Option<&WorkspaceSpec>,
) -> Result<RestoreReport, RestoreError> {
    let mut report = RestoreReport::default();

    let effective_ws_filter = target_workspace.map(|s| s.id).or(session.workspace);
    let effective_monitor = target_workspace
        .map(|s| s.monitor.as_str())
        .or(session.monitor.as_deref());

    let remapped_clients: Vec<SessionClient> = session
        .clients
        .iter()
        .cloned()
        .map(|mut c| {
            if let Some(spec) = target_workspace {
                c.workspace = spec.id;
                c.monitor = spec.monitor.clone();
            }
            c
        })
        .collect();

    // Fetch current monitors once so we only dispatch moveworkspacetomonitor for connected outputs.
    let connected_monitors: HashSet<String> = if !dry_run {
        hyprctl
            .get_monitors()
            .unwrap_or_default()
            .into_iter()
            .map(|m| m.name)
            .collect()
    } else {
        HashSet::new()
    };

    // Fetch current windows once to detect already-running duplicates
    // (preserving their addresses so they can still anchor tiled splits).
    let mut existing_windows: HashMap<(String, i32), Vec<String>> = HashMap::new();
    if !dry_run {
        if let Ok(current) = hyprctl.get_clients() {
            for c in current {
                existing_windows
                    .entry((c.class, c.workspace.id))
                    .or_default()
                    .push(c.address);
            }
        }
    }

    // Detect if profile-based Brave restore applies.
    let brave_config = config.apps.get("brave-browser");
    let brave_default_ws = brave_config.and_then(|c| c.default_workspace).unwrap_or(1);
    let brave_profile_ws = brave_config.and_then(|c| c.profile_workspaces.as_ref());
    let brave_profiles_to_restore: Vec<&crate::session::BraveProfile> = if brave_config.is_some() {
        session
            .brave_profiles
            .iter()
            .filter(|p| {
                effective_ws_filter.is_none_or(|target_ws| {
                    let ws = brave_profile_ws
                        .and_then(|m| m.get(&p.directory))
                        .copied()
                        .unwrap_or(brave_default_ws);
                    ws == target_ws
                })
            })
            .collect()
    } else {
        vec![]
    };
    let has_brave_profiles = !brave_profiles_to_restore.is_empty();

    // Group by workspace (BTreeMap gives us sorted workspace order for free).
    let mut by_workspace: BTreeMap<i32, Vec<&SessionClient>> = BTreeMap::new();
    for client in &remapped_clients {
        by_workspace
            .entry(client.workspace)
            .or_default()
            .push(client);
    }

    let mut dry_run_counter = 0usize;

    for (ws, clients) in by_workspace {
        if let Some(mon) = effective_monitor {
            if dry_run {
                report
                    .details
                    .push(format!("  hyprctl dispatch moveworkspacetomonitor {ws} {mon}"));
            } else if connected_monitors.contains(mon) {
                let _ = hyprctl.dispatch(&format!("moveworkspacetomonitor {ws} {mon}"));
            }
        }

        let mut tiled: Vec<&SessionClient> = Vec::new();
        let mut floating: Vec<&SessionClient> = Vec::new();

        for client in clients {
            // Skip brave-browser windows when profiles are available (handled after main loop).
            if has_brave_profiles && client.class == "brave-browser" {
                continue;
            }
            if client.floating {
                floating.push(client);
            } else {
                tiled.push(client);
            }
        }

        // Restore tiled windows using a BSP split tree reconstructed from their
        // saved geometry so Hyprland's dwindle layout reproduces the original
        // splits (e.g. 2x2 grids, stacked columns, custom split ratios).
        if let Some(tree) = build_bsp_tree(&tiled) {
            let mut ctx = RestoreCtx {
                hyprctl,
                config,
                dry_run,
                verbose,
                existing_windows: &mut existing_windows,
                report: &mut report,
                dry_run_counter: &mut dry_run_counter,
            };
            let root_client = first_leaf(&tree);
            let root_anchor = restore_one_client(root_client, None, &mut ctx);
            expand_bsp_node(&tree, root_anchor, &mut ctx);
        }

        // Restore floating windows after tiled windows (top-to-bottom, left-to-right).
        floating.sort_by(|a, b| a.at[1].cmp(&b.at[1]).then(a.at[0].cmp(&b.at[0])));
        for client in floating {
            let mut ctx = RestoreCtx {
                hyprctl,
                config,
                dry_run,
                verbose,
                existing_windows: &mut existing_windows,
                report: &mut report,
                dry_run_counter: &mut dry_run_counter,
            };
            let _ = restore_one_client(client, None, &mut ctx);
        }

        // Re-bind newly created workspace to the target monitor after clients land.
        if !dry_run {
            if let Some(mon) = effective_monitor {
                if connected_monitors.contains(mon) {
                    let _ = hyprctl.dispatch(&format!("moveworkspacetomonitor {ws} {mon}"));
                }
            }
        }
    }

    // Restore Brave profiles (one window per profile).
    if has_brave_profiles {
        let binary = brave_config
            .and_then(|c| c.binary.clone())
            .unwrap_or_else(|| "brave".to_string());

        if !dry_run && which::which(&binary).is_err() {
            let msg = format!("SKIP: binary '{}' not found for Brave profiles", binary);
            report.details.push(msg);
            report.skipped += brave_profiles_to_restore.len();
        } else {
            for profile in &brave_profiles_to_restore {
                let ws = brave_profile_ws
                    .and_then(|m| m.get(&profile.directory))
                    .copied()
                    .unwrap_or(brave_default_ws);

                if dry_run {
                    report.details.push(format!(
                        "[dry-run] brave profile \"{}\" ({}) → ws={}",
                        profile.name, profile.directory, ws
                    ));
                    report.details.push(format!(
                        "  {} --profile-directory={}",
                        binary, profile.directory
                    ));
                    report.details.push(format!(
                        "  hyprctl dispatch movetoworkspacesilent {},address:0xNEW",
                        ws
                    ));
                    report.restored += 1;
                    continue;
                }

                // Snapshot existing addresses BEFORE spawning (avoid race condition).
                let before: HashSet<String> = hyprctl
                    .get_clients()
                    .unwrap_or_default()
                    .into_iter()
                    .map(|c| c.address)
                    .collect();

                // Launch brave with profile directory.
                let spawn_result = Command::new(&binary)
                    .arg(format!("--profile-directory={}", profile.directory))
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn();

                match spawn_result {
                    Ok(_) => {
                        let timeout =
                            Duration::from_millis(config.general.window_detect_timeout_ms);
                        let poll_interval = Duration::from_millis(100);
                        let start = Instant::now();

                        let new_addr = loop {
                            if start.elapsed() > timeout {
                                report.details.push(format!(
                                    "FAIL: timeout waiting for brave profile \"{}\"",
                                    profile.name
                                ));
                                report.failed += 1;
                                break None;
                            }
                            thread::sleep(poll_interval);

                            if let Ok(current) = hyprctl.get_clients() {
                                if let Some(w) = current.into_iter().find(|c| {
                                    !before.contains(&c.address) && c.class == "brave-browser"
                                }) {
                                    break Some(w.address);
                                }
                            }
                        };

                        if let Some(addr) = new_addr {
                            // Move to target workspace (no pixel positioning for Brave).
                            let _ = hyprctl.dispatch(&format!(
                                "movetoworkspacesilent {},address:{}",
                                ws, addr
                            ));

                            if verbose {
                                report.details.push(format!(
                                    "OK: brave profile \"{}\" ({}) → ws={}",
                                    profile.name, profile.directory, ws
                                ));
                            }
                            report.restored += 1;
                        }

                        // Throttle between launches.
                        thread::sleep(Duration::from_millis(config.general.restore_delay_ms));
                    }
                    Err(e) => {
                        report.details.push(format!(
                            "FAIL: brave profile \"{}\" — spawn error: {}",
                            profile.name, e
                        ));
                        report.failed += 1;
                    }
                }
            }
        }
    }

    Ok(report)
}

// ── BSP tiled layout reconstruction ─────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SplitAxis {
    /// Left | Right split (new window placed to the right via `preselect r`).
    Vertical,
    /// Top / Bottom split (new window placed below via `preselect d`).
    Horizontal,
}

impl SplitAxis {
    fn preselect_dir(self) -> &'static str {
        match self {
            SplitAxis::Vertical => "r",
            SplitAxis::Horizontal => "d",
        }
    }
}

#[derive(Debug)]
enum BspNode<'a> {
    Leaf(&'a SessionClient),
    Split {
        axis: SplitAxis,
        /// Hyprland dwindle splitratio in `[0.1, 1.9]` (`1.0` = 50/50 split).
        ratio: f32,
        first: Box<BspNode<'a>>,
        second: Box<BspNode<'a>>,
    },
}

fn first_leaf<'a>(node: &'a BspNode<'a>) -> &'a SessionClient {
    match node {
        BspNode::Leaf(c) => c,
        BspNode::Split { first, .. } => first_leaf(first),
    }
}

/// Reconstruct a binary space partition (dwindle split tree) from tiled window
/// rectangles on a single workspace.
fn build_bsp_tree<'a>(clients: &[&'a SessionClient]) -> Option<BspNode<'a>> {
    if clients.is_empty() {
        return None;
    }
    if clients.len() == 1 {
        return Some(BspNode::Leaf(clients[0]));
    }

    // Pixel tolerance when checking whether a cut line separates two halves
    // without crossing through any window's interior.
    const TOL: i32 = 4;

    struct CutCandidate<'a> {
        axis: SplitAxis,
        ratio: f32,
        balance_err: f32,
        first: Vec<&'a SessionClient>,
        second: Vec<&'a SessionClient>,
    }

    let mut best_cut: Option<CutCandidate<'a>> = None;

    let min_x = clients.iter().map(|c| c.at[0]).min().unwrap_or(0);
    let max_x = clients
        .iter()
        .map(|c| c.at[0] + c.size[0])
        .max()
        .unwrap_or(0);
    let min_y = clients.iter().map(|c| c.at[1]).min().unwrap_or(0);
    let max_y = clients
        .iter()
        .map(|c| c.at[1] + c.size[1])
        .max()
        .unwrap_or(0);

    // Candidate vertical cuts (left | right) at each client's right edge.
    let mut x_edges: Vec<i32> = clients.iter().map(|c| c.at[0] + c.size[0]).collect();
    x_edges.sort_unstable();
    x_edges.dedup();
    for cut in x_edges {
        let left: Vec<&'a SessionClient> = clients
            .iter()
            .copied()
            .filter(|c| c.at[0] + c.size[0] <= cut + TOL)
            .collect();
        let right: Vec<&'a SessionClient> = clients
            .iter()
            .copied()
            .filter(|c| c.at[0] >= cut - TOL)
            .collect();
        if !left.is_empty() && !right.is_empty() && left.len() + right.len() == clients.len() {
            let left_max = left.iter().map(|c| c.at[0] + c.size[0]).max().unwrap();
            let right_min = right.iter().map(|c| c.at[0]).min().unwrap();
            let mid = (left_max + right_min) as f32 / 2.0;
            let span = (max_x - min_x).max(1) as f32;
            let frac = ((mid - min_x as f32) / span).clamp(0.05, 0.95);
            let ratio = (frac * 2.0).clamp(0.1, 1.9);
            let balance_err = (frac - 0.5).abs();
            if best_cut
                .as_ref()
                .is_none_or(|b| balance_err < b.balance_err - 1e-4)
            {
                best_cut = Some(CutCandidate {
                    axis: SplitAxis::Vertical,
                    ratio,
                    balance_err,
                    first: left,
                    second: right,
                });
            }
        }
    }

    // Candidate horizontal cuts (top / bottom) at each client's bottom edge.
    let mut y_edges: Vec<i32> = clients.iter().map(|c| c.at[1] + c.size[1]).collect();
    y_edges.sort_unstable();
    y_edges.dedup();
    for cut in y_edges {
        let top: Vec<&'a SessionClient> = clients
            .iter()
            .copied()
            .filter(|c| c.at[1] + c.size[1] <= cut + TOL)
            .collect();
        let bottom: Vec<&'a SessionClient> = clients
            .iter()
            .copied()
            .filter(|c| c.at[1] >= cut - TOL)
            .collect();
        if !top.is_empty() && !bottom.is_empty() && top.len() + bottom.len() == clients.len() {
            let top_max = top.iter().map(|c| c.at[1] + c.size[1]).max().unwrap();
            let bottom_min = bottom.iter().map(|c| c.at[1]).min().unwrap();
            let mid = (top_max + bottom_min) as f32 / 2.0;
            let span = (max_y - min_y).max(1) as f32;
            let frac = ((mid - min_y as f32) / span).clamp(0.05, 0.95);
            let ratio = (frac * 2.0).clamp(0.1, 1.9);
            let balance_err = (frac - 0.5).abs();
            if best_cut
                .as_ref()
                .is_none_or(|b| balance_err < b.balance_err - 1e-4)
            {
                best_cut = Some(CutCandidate {
                    axis: SplitAxis::Horizontal,
                    ratio,
                    balance_err,
                    first: top,
                    second: bottom,
                });
            }
        }
    }

    if let Some(cut) = best_cut {
        let first = build_bsp_tree(&cut.first)?;
        let second = build_bsp_tree(&cut.second)?;
        Some(BspNode::Split {
            axis: cut.axis,
            ratio: cut.ratio,
            first: Box::new(first),
            second: Box::new(second),
        })
    } else {
        // Fallback if windows overlap or lack a clean guillotine cut:
        // sort top-to-bottom, left-to-right and chain splits.
        let mut sorted = clients.to_vec();
        sorted.sort_by(|a, b| a.at[1].cmp(&b.at[1]).then(a.at[0].cmp(&b.at[0])));
        let first = BspNode::Leaf(sorted[0]);
        let second = build_bsp_tree(&sorted[1..])?;
        let axis = if sorted[1].at[1] > sorted[0].at[1] + sorted[0].size[1] / 2 {
            SplitAxis::Horizontal
        } else {
            SplitAxis::Vertical
        };
        Some(BspNode::Split {
            axis,
            ratio: 1.0,
            first: Box::new(first),
            second: Box::new(second),
        })
    }
}

struct RestoreCtx<'a> {
    hyprctl: &'a dyn HyprctlClient,
    config: &'a Config,
    dry_run: bool,
    verbose: bool,
    existing_windows: &'a mut HashMap<(String, i32), Vec<String>>,
    report: &'a mut RestoreReport,
    dry_run_counter: &'a mut usize,
}

fn expand_bsp_node(node: &BspNode<'_>, first_anchor: Option<String>, ctx: &mut RestoreCtx<'_>) {
    let BspNode::Split {
        axis,
        ratio,
        first,
        second,
    } = node
    else {
        return;
    };

    let second_client = first_leaf(second);
    let preselect = first_anchor.as_deref().map(|addr| (addr, *axis));
    let second_anchor = restore_one_client(second_client, preselect, ctx);

    // Apply non-default split ratio while this split node is still the
    // immediate parent of `first_anchor` (before subdividing `first`).
    if let (Some(ref anchor), Some(_)) = (&first_anchor, &second_anchor) {
        if (*ratio - 1.0).abs() > 0.05 {
            if ctx.dry_run {
                ctx.report.details.push(format!(
                    "  hyprctl dispatch focuswindow address:{anchor}"
                ));
                ctx.report.details.push(format!(
                    "  hyprctl dispatch layoutmsg splitratio {ratio:.2} exact"
                ));
            } else {
                let _ = ctx
                    .hyprctl
                    .dispatch(&format!("focuswindow address:{anchor}"));
                let _ = ctx
                    .hyprctl
                    .dispatch(&format!("layoutmsg splitratio {ratio:.2} exact"));
            }
        }
    }

    expand_bsp_node(first, first_anchor, ctx);
    expand_bsp_node(second, second_anchor, ctx);
}

/// Restore a single client (handling dry-run, duplicate detection, binary
/// validation, and optional dwindle preselect), returning its live window
/// address when available.
fn restore_one_client(
    client: &SessionClient,
    preselect: Option<(&str, SplitAxis)>,
    ctx: &mut RestoreCtx<'_>,
) -> Option<String> {
    if ctx.dry_run {
        *ctx.dry_run_counter += 1;
        let fake_addr = format!("0xNEW{}", *ctx.dry_run_counter);
        let cmds = build_dispatch_commands(client);
        ctx.report.details.push(format!(
            "[dry-run] ws={} {} → {}",
            client.workspace, client.class, client.launch.command
        ));
        if let Some((anchor, axis)) = preselect {
            ctx.report.details.push(format!(
                "  hyprctl dispatch focuswindow address:{anchor}"
            ));
            ctx.report.details.push(format!(
                "  hyprctl dispatch layoutmsg preselect {}",
                axis.preselect_dir()
            ));
        }
        for cmd in &cmds {
            ctx.report.details.push(format!("  hyprctl dispatch {cmd}"));
        }
        ctx.report.restored += 1;
        return Some(fake_addr);
    }

    // Duplicate detection: skip if an instance already exists on this workspace,
    // returning its address so remaining tiled splits can still anchor on it.
    let key = (client.class.clone(), client.workspace);
    if let Some(addrs) = ctx.existing_windows.get_mut(&key) {
        if let Some(existing_addr) = addrs.pop() {
            let msg = format!("SKIP: {} already on ws={}", client.class, client.workspace);
            ctx.report.details.push(msg);
            ctx.report.skipped += 1;
            return Some(existing_addr);
        }
    }

    // Validate the binary is available before changing focus or attempting to spawn.
    if which::which(&client.launch.command).is_err() {
        let msg = format!(
            "SKIP: binary '{}' not found for {}",
            client.launch.command, client.class
        );
        ctx.report.details.push(msg);
        ctx.report.skipped += 1;
        return None;
    }

    match restore_single_client(client, preselect, ctx.hyprctl, ctx.config, ctx.verbose) {
        Ok((addr, msg)) => {
            if ctx.verbose {
                ctx.report.details.push(msg);
            }
            ctx.report.restored += 1;
            Some(addr)
        }
        Err(e) => {
            let msg = format!("FAIL: {} — {e}", client.class);
            ctx.report.details.push(msg);
            ctx.report.failed += 1;
            None
        }
    }
}

// ── Per-client restore logic ────────────────────────────────────────────────

fn restore_single_client(
    client: &SessionClient,
    preselect: Option<(&str, SplitAxis)>,
    hyprctl: &dyn HyprctlClient,
    config: &Config,
    _verbose: bool,
) -> Result<(String, String), RestoreError> {
    // 1. Snapshot existing window addresses before launching.
    let before: HashSet<String> = hyprctl
        .get_clients()?
        .into_iter()
        .map(|c| c.address)
        .collect();

    // 1b. If tiling relative to an anchor window, focus it and preselect the
    //     split direction before spawning so Hyprland places the new window
    //     in the desired slot. (Best-effort so non-dwindle layouts still work.)
    if let Some((anchor, axis)) = preselect {
        let _ = hyprctl.dispatch(&format!("focuswindow address:{anchor}"));
        let _ = hyprctl.dispatch(&format!("layoutmsg preselect {}", axis.preselect_dir()));
    }

    // 2. Build and spawn the launch command.
    let launch_cmd = build_launch_command(client);
    Command::new(&launch_cmd[0])
        .args(&launch_cmd[1..])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| {
            HyprctlError::CommandFailed(format!("spawn '{}' failed: {e}", client.launch.command))
        })?;

    // 3. Poll for the new window (address not in snapshot + class match).
    let timeout = Duration::from_millis(config.general.window_detect_timeout_ms);
    let poll_interval = Duration::from_millis(100);
    let start = Instant::now();

    let (new_addr, spawned_ws) = loop {
        if start.elapsed() > timeout {
            return Err(RestoreError::Hyprctl(HyprctlError::CommandFailed(format!(
                "timeout waiting for '{}' window to appear",
                client.class
            ))));
        }
        thread::sleep(poll_interval);

        let current = hyprctl.get_clients()?;
        if let Some(w) = current
            .into_iter()
            .find(|c| !before.contains(&c.address) && c.class == client.class)
        {
            break (w.address, w.workspace.id);
        }
    };

    // 4. Move to target workspace if it didn't already open there.
    //    When moving into a preselected slot, re-apply focus + preselect first.
    if spawned_ws != client.workspace {
        if let Some((anchor, axis)) = preselect {
            let _ = hyprctl.dispatch(&format!("focuswindow address:{anchor}"));
            let _ = hyprctl.dispatch(&format!("layoutmsg preselect {}", axis.preselect_dir()));
        }
        hyprctl.dispatch(&format!(
            "movetoworkspacesilent {},address:{}",
            client.workspace, new_addr
        ))?;
    }

    // 5. Apply floating state, then resize and position (pixel geometry only
    //    applies to floating windows; tiled windows are arranged by the layout).
    if client.floating {
        hyprctl.dispatch(&format!("togglefloating address:{}", new_addr))?;
        hyprctl.dispatch(&format!(
            "resizewindowpixel exact {} {},address:{}",
            client.size[0], client.size[1], new_addr
        ))?;
        hyprctl.dispatch(&format!(
            "movewindowpixel exact {} {},address:{}",
            client.at[0], client.at[1], new_addr
        ))?;
    }

    // 6. Apply fullscreen state.
    if client.fullscreen > 0 {
        hyprctl.dispatch(&format!("fullscreen {}", client.fullscreen))?;
    }

    // 7. Throttle subsequent launches to give the compositor time to settle.
    thread::sleep(Duration::from_millis(config.general.restore_delay_ms));

    Ok((
        new_addr,
        format!(
            "OK: {} → ws={} at {:?}",
            client.class, client.workspace, client.at
        ),
    ))
}

// ── Command builders (pure functions, unit-testable) ─────────────────────────

/// Returns the flag needed to force single-instance browsers and editors to
/// open a brand-new window rather than focusing/opening a tab in an existing
/// window on another workspace or monitor.
fn new_window_flag(client: &SessionClient) -> Option<&'static str> {
    let cls = client.class.to_ascii_lowercase();
    let bin = std::path::Path::new(&client.launch.command)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(&client.launch.command)
        .to_ascii_lowercase();

    const NEW_WINDOW_APPS: &[&str] = &[
        // Chromium-family browsers
        "google-chrome",
        "google-chrome-stable",
        "google-chrome-beta",
        "google-chrome-unstable",
        "chromium",
        "chromium-browser",
        "brave-browser",
        "brave",
        "vivaldi-stable",
        "vivaldi",
        "vivaldi-flatpak",
        "microsoft-edge",
        "microsoft-edge-stable",
        "opera",
        // Firefox-family browsers
        "firefox",
        "firefox-developer-edition",
        "firefox-nightly",
        "librewolf",
        "zen",
        "zen-browser",
        "zen-alpha",
        "floorp",
        "waterfox",
        // Electron / multi-window editors
        "code",
        "code-oss",
        "code-url-handler",
        "vscodium",
        "codium",
        "cursor",
        "windsurf",
        "antigravity",
    ];

    const DASH_N_APPS: &[&str] = &["sublime_text", "subl", "zed", "dev.zed.zed", "zeditor"];

    if NEW_WINDOW_APPS.iter().any(|&a| a == cls || a == bin) {
        return Some("--new-window");
    }
    if DASH_N_APPS.iter().any(|&a| a == cls || a == bin) {
        return Some("-n");
    }
    None
}

/// Returns the `<XDG_CONFIG_HOME>` subdirectory containing Chromium's `Local State`
/// for Chromium-family browsers, or `None` for other applications.
fn chromium_config_subdir(client: &SessionClient) -> Option<&'static str> {
    let cls = client.class.to_ascii_lowercase();
    let bin = Path::new(&client.launch.command)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(&client.launch.command)
        .to_ascii_lowercase();

    for key in [bin.as_str(), cls.as_str()] {
        let dir = match key {
            "google-chrome" | "google-chrome-stable" => Some("google-chrome"),
            "google-chrome-beta" => Some("google-chrome-beta"),
            "google-chrome-unstable" => Some("google-chrome-unstable"),
            "chromium" | "chromium-browser" | "ungoogled-chromium" => Some("chromium"),
            "brave" | "brave-browser" | "brave-browser-stable" => {
                Some("BraveSoftware/Brave-Browser")
            }
            "microsoft-edge" | "microsoft-edge-stable" => Some("microsoft-edge"),
            "microsoft-edge-beta" => Some("microsoft-edge-beta"),
            "microsoft-edge-dev" => Some("microsoft-edge-dev"),
            "vivaldi" | "vivaldi-stable" | "vivaldi-flatpak" => Some("vivaldi"),
            "vivaldi-snapshot" => Some("vivaldi-snapshot"),
            "opera" => Some("opera"),
            "opera-beta" => Some("opera-beta"),
            "opera-developer" => Some("opera-developer"),
            "thorium-browser" => Some("thorium"),
            _ => None,
        };
        if dir.is_some() {
            return dir;
        }
    }
    None
}

/// Reads the last-used profile directory name (e.g. `"Default"` or `"Profile 2"`)
/// from a Chromium `Local State` JSON file so restoring bypasses Chrome's Profile
/// Picker on cold start and opens subsequent windows in the same profile.
fn read_chromium_last_used_profile(local_state_path: &Path) -> Option<String> {
    let text = std::fs::read_to_string(local_state_path).ok()?;
    let root: serde_json::Value = serde_json::from_str(&text).ok()?;
    let profile = root.get("profile")?.as_object()?;

    let valid: Option<HashSet<&str>> = profile
        .get("info_cache")
        .and_then(|v| v.as_object())
        .filter(|m| !m.is_empty())
        .map(|m| m.keys().map(String::as_str).collect());

    let is_valid = |name: &str| {
        !name.trim().is_empty() && valid.as_ref().is_none_or(|set| set.contains(name))
    };

    if let Some(last_used) = profile.get("last_used").and_then(|v| v.as_str()) {
        if is_valid(last_used) {
            return Some(last_used.to_string());
        }
    }

    if let Some(last_active) = profile.get("last_active_profiles").and_then(|v| v.as_array()) {
        for item in last_active {
            if let Some(s) = item.as_str() {
                if is_valid(s) {
                    return Some(s.to_string());
                }
            }
        }
    }

    if let Some(set) = valid {
        if set.contains("Default") {
            return Some("Default".to_string());
        }
        let mut keys: Vec<&str> = set.into_iter().collect();
        keys.sort_unstable();
        return keys.first().map(|s| (*s).to_string());
    }

    None
}

fn has_chromium_profile_override(args: &[String]) -> bool {
    args.iter().any(|a| {
        a == "--profile-directory"
            || a.starts_with("--profile-directory=")
            || a == "--incognito"
            || a == "--guest"
            || a == "--temp-profile"
            || a == "--app"
            || a.starts_with("--app=")
            || a == "--app-id"
            || a.starts_with("--app-id=")
            || a == "--user-data-dir"
            || a.starts_with("--user-data-dir=")
    })
}

fn xdg_config_root() -> Option<PathBuf> {
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
        if !xdg.trim().is_empty() {
            return Some(PathBuf::from(xdg));
        }
    }
    dirs::config_dir()
}

/// Build the argv vector used to spawn `client`'s application, reading Chromium
/// `Local State` from `config_root` when resolving the default profile directory.
fn build_launch_command_with_config_dir(
    client: &SessionClient,
    config_root: Option<&Path>,
) -> Vec<String> {
    let mut cmd = vec![client.launch.command.clone()];
    if let Some(flag) = new_window_flag(client) {
        let already = client
            .launch
            .args
            .iter()
            .any(|a| a == flag || a == "--new-window" || a == "-n");
        if !already {
            cmd.push(flag.to_string());
        }
    }
    if let (Some(root), Some(subdir)) = (config_root, chromium_config_subdir(client)) {
        if !has_chromium_profile_override(&client.launch.args) {
            if let Some(profile) =
                read_chromium_last_used_profile(&root.join(subdir).join("Local State"))
            {
                cmd.push(format!("--profile-directory={profile}"));
            }
        }
    }
    cmd.extend(client.launch.args.clone());

    if client.class == "kitty" {
        if let Some(hint) = &client.launch.hint {
            // Single-quote-escape the hint so it survives the shell invocation.
            let escaped = hint.replace('\'', "'\\''");
            cmd.push("-e".to_string());
            cmd.push("zsh".to_string());
            cmd.push("-c".to_string());
            cmd.push(format!("echo '{escaped}'; exec zsh"));
        }
    }

    cmd
}

/// Build the argv vector used to spawn `client`'s application.
///
/// For `kitty` windows that carry a `hint` (e.g. the last shell command),
/// we append `-e zsh -c "<hint>; exec zsh"` so the terminal opens with
/// that hint visible and then drops to an interactive shell.
///
/// For single-instance browsers and multi-window editors, injects
/// `--new-window` (or `-n` for Sublime/Zed) unless already present so
/// restoring opens a fresh window even if the app is already running on
/// another workspace or monitor. For Chromium-family browsers without an
/// explicit `--profile-directory`, also injects `--profile-directory=<last_used>`
/// from `<XDG_CONFIG_HOME>/<browser>/Local State` so cold-start restores bypass
/// Chrome's Profile Picker and restore multiple windows cleanly.
pub fn build_launch_command(client: &SessionClient) -> Vec<String> {
    let cfg = xdg_config_root();
    build_launch_command_with_config_dir(client, cfg.as_deref())
}

/// Build the list of `hyprctl dispatch` argument strings that would be
/// issued for a given client.  Used both by the dry-run path and by tests.
pub fn build_dispatch_commands(client: &SessionClient) -> Vec<String> {
    let addr = "address:0xNEW";
    let launch = build_launch_command(client);

    let mut cmds = vec![
        format!("exec {}", launch.join(" ")),
        format!("movetoworkspacesilent {},{}", client.workspace, addr),
    ];

    if client.floating {
        cmds.push(format!("togglefloating {addr}"));
        cmds.push(format!(
            "resizewindowpixel exact {} {},{}",
            client.size[0], client.size[1], addr
        ));
        cmds.push(format!(
            "movewindowpixel exact {} {},{}",
            client.at[0], client.at[1], addr
        ));
    }
    if client.fullscreen > 0 {
        cmds.push(format!("fullscreen {}", client.fullscreen));
    }

    cmds
}

// ── Tests ────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{AppConfig, FilterConfig, GeneralConfig};
    use crate::hyprctl::{HyprClient, HyprMonitor};
    use crate::session::{BraveProfile, LaunchInfo, Session, SessionClient};
    use chrono::Utc;
    use std::cell::RefCell;

    // ── Helpers ──────────────────────────────────────────────────────────────

    fn make_client(
        class: &str,
        workspace: i32,
        at: [i32; 2],
        size: [i32; 2],
        floating: bool,
        fullscreen: u8,
        command: &str,
        args: Vec<String>,
        hint: Option<String>,
    ) -> SessionClient {
        SessionClient {
            class: class.to_string(),
            title: class.to_string(),
            workspace,
            monitor: "DP-1".to_string(),
            at,
            size,
            floating,
            fullscreen,
            focus_history_id: 0,
            launch: LaunchInfo {
                command: command.to_string(),
                args,
                hint,
            },
        }
    }

    fn make_session(clients: Vec<SessionClient>) -> Session {
        Session {
            name: "test".to_string(),
            created_at: Utc::now(),
            hyprland_version: "0.54.0".to_string(),
            workspace: None,
            monitor: None,
            monitors: vec![],
            clients,
            brave_profiles: vec![],
        }
    }

    // ── MockHyprctl ───────────────────────────────────────────────────────────

    /// A mock that returns pre-programmed client snapshots on successive
    /// `get_clients()` calls, simulating a new window appearing.
    struct MockHyprctl {
        /// One entry per `get_clients()` call; last entry is repeated if exhausted.
        client_states: RefCell<Vec<Vec<HyprClient>>>,
        state_index: RefCell<usize>,
        dispatches: RefCell<Vec<String>>,
    }

    impl MockHyprctl {
        fn new(client_states: Vec<Vec<HyprClient>>) -> Self {
            Self {
                client_states: RefCell::new(client_states),
                state_index: RefCell::new(0),
                dispatches: RefCell::new(Vec::new()),
            }
        }

        fn dispatches(&self) -> Vec<String> {
            self.dispatches.borrow().clone()
        }
    }

    impl HyprctlClient for MockHyprctl {
        fn get_clients(&self) -> Result<Vec<HyprClient>, HyprctlError> {
            let idx = *self.state_index.borrow();
            let states = self.client_states.borrow();
            // Clamp to last state once exhausted.
            let effective = idx.min(states.len().saturating_sub(1));
            let result = states.get(effective).cloned().unwrap_or_default();
            drop(states);
            *self.state_index.borrow_mut() = idx + 1;
            Ok(result)
        }

        fn get_monitors(&self) -> Result<Vec<HyprMonitor>, HyprctlError> {
            Ok(vec![])
        }

        fn dispatch(&self, args: &str) -> Result<(), HyprctlError> {
            self.dispatches.borrow_mut().push(args.to_string());
            Ok(())
        }

        fn get_hyprland_version(&self) -> Result<String, HyprctlError> {
            Ok("0.54.1".to_string())
        }
    }

    // ── Test: dry-run generates commands without dispatching ─────────────────

    #[test]
    fn test_restore_dry_run_generates_commands() {
        let client = make_client(
            "kitty",
            1,
            [100, 200],
            [800, 600],
            false,
            0,
            "kitty",
            vec!["--directory".to_string(), "/home/user".to_string()],
            Some("claude --continue".to_string()),
        );
        let session = make_session(vec![client]);
        let config = Config::default();
        // The mock will never be called for dispatches in dry-run mode.
        let mock = MockHyprctl::new(vec![]);

        let report = restore_session(&session, &mock, &config, true, true, None).unwrap();

        // Dry-run should count the client as "restored" and emit detail lines.
        assert_eq!(report.restored, 1);
        assert_eq!(report.skipped, 0);
        assert_eq!(report.failed, 0);
        // At minimum: one header line + one or more dispatch lines.
        assert!(
            !report.details.is_empty(),
            "dry-run should produce detail lines"
        );
        // Header line must mention the client class.
        let header = &report.details[0];
        assert!(
            header.contains("kitty"),
            "header should contain class name; got: {header}"
        );
        assert!(
            header.contains("[dry-run]"),
            "header should be tagged [dry-run]; got: {header}"
        );
        // No real dispatches should have been recorded.
        assert!(
            mock.dispatches().is_empty(),
            "dry-run must not send real hyprctl dispatches"
        );
    }

    // ── Test: build_launch_command for kitty with hint ───────────────────────

    #[test]
    fn test_build_launch_command_kitty_with_hint() {
        let client = make_client(
            "kitty",
            1,
            [0, 0],
            [800, 600],
            false,
            0,
            "kitty",
            vec!["--directory".to_string(), "/home/user/project".to_string()],
            Some("claude --continue".to_string()),
        );

        let cmd = build_launch_command(&client);

        // argv[0] is the binary.
        assert_eq!(cmd[0], "kitty");
        // Existing args are preserved before the hint block.
        assert!(
            cmd.contains(&"--directory".to_string()),
            "should keep --directory arg"
        );
        assert!(
            cmd.contains(&"/home/user/project".to_string()),
            "should keep directory value"
        );
        // The hint block must be present.
        let joined = cmd.join(" ");
        assert!(
            joined.contains("-e zsh -c"),
            "kitty hint should inject '-e zsh -c'; got: {joined}"
        );
        assert!(
            joined.contains("claude --continue"),
            "hint content should appear in command; got: {joined}"
        );
        assert!(
            joined.contains("exec zsh"),
            "hint block should drop to interactive zsh; got: {joined}"
        );
    }

    // ── Test: build_launch_command for a generic binary ─────────────────────

    #[test]
    fn test_build_launch_command_generic() {
        let client = make_client(
            "obsidian",
            1,
            [0, 0],
            [1280, 800],
            false,
            0,
            "obsidian",
            vec!["--vault=notes".to_string()],
            None,
        );

        let cmd = build_launch_command(&client);

        assert_eq!(cmd[0], "obsidian");
        assert_eq!(cmd[1], "--vault=notes");
        assert_eq!(
            cmd.len(),
            2,
            "no extra args should be appended for generic apps"
        );
    }

    #[test]
    fn test_build_launch_command_injects_new_window_for_browsers_and_editors() {
        let chrome = make_client(
            "google-chrome",
            1,
            [0, 0],
            [1280, 800],
            false,
            0,
            "google-chrome",
            vec!["--profile-directory=Profile 1".to_string()],
            None,
        );
        assert_eq!(
            build_launch_command(&chrome),
            vec!["google-chrome", "--new-window", "--profile-directory=Profile 1"]
        );

        // Does not duplicate --new-window when already present.
        let chrome_dup = make_client(
            "google-chrome",
            1,
            [0, 0],
            [1280, 800],
            false,
            0,
            "google-chrome",
            vec!["--new-window".to_string()],
            None,
        );
        assert_eq!(
            build_launch_command_with_config_dir(&chrome_dup, None),
            vec!["google-chrome", "--new-window"]
        );

        let firefox = make_client("firefox", 1, [0, 0], [1280, 800], false, 0, "firefox", vec![], None);
        assert_eq!(build_launch_command(&firefox), vec!["firefox", "--new-window"]);

        let subl = make_client("sublime_text", 1, [0, 0], [1280, 800], false, 0, "subl", vec![], None);
        assert_eq!(build_launch_command(&subl), vec!["subl", "-n"]);
    }

    #[test]
    fn test_build_launch_command_injects_chromium_last_used_profile() {
        let tmp = tempfile::tempdir().unwrap();
        let chrome_dir = tmp.path().join("google-chrome");
        std::fs::create_dir_all(&chrome_dir).unwrap();
        std::fs::write(
            chrome_dir.join("Local State"),
            r#"{"profile":{"last_used":"Profile 2","last_active_profiles":["Default"],"info_cache":{"Default":{},"Profile 2":{}}}}"#,
        )
        .unwrap();

        // No saved profile arg -> injects --new-window and last_used profile.
        let chrome = make_client(
            "google-chrome",
            1,
            [0, 0],
            [1280, 800],
            false,
            0,
            "google-chrome",
            vec![],
            None,
        );
        assert_eq!(
            build_launch_command_with_config_dir(&chrome, Some(tmp.path())),
            vec![
                "google-chrome",
                "--new-window",
                "--profile-directory=Profile 2"
            ]
        );

        // Explicit --profile-directory in saved args is preserved without duplication.
        let chrome_explicit = make_client(
            "google-chrome",
            1,
            [0, 0],
            [1280, 800],
            false,
            0,
            "google-chrome",
            vec!["--profile-directory=Default".to_string()],
            None,
        );
        assert_eq!(
            build_launch_command_with_config_dir(&chrome_explicit, Some(tmp.path())),
            vec![
                "google-chrome",
                "--new-window",
                "--profile-directory=Default"
            ]
        );

        // Chrome PWA (--app-id) or --incognito does not inject --profile-directory.
        let chrome_pwa = make_client(
            "google-chrome",
            1,
            [0, 0],
            [1280, 800],
            false,
            0,
            "google-chrome",
            vec!["--app-id=abcdef".to_string()],
            None,
        );
        assert_eq!(
            build_launch_command_with_config_dir(&chrome_pwa, Some(tmp.path())),
            vec!["google-chrome", "--new-window", "--app-id=abcdef"]
        );

        // Stale last_used falls back to last_active_profiles.
        std::fs::write(
            chrome_dir.join("Local State"),
            r#"{"profile":{"last_used":"Deleted","last_active_profiles":["Default"],"info_cache":{"Default":{}}}}"#,
        )
        .unwrap();
        assert_eq!(
            build_launch_command_with_config_dir(&chrome, Some(tmp.path())),
            vec![
                "google-chrome",
                "--new-window",
                "--profile-directory=Default"
            ]
        );

        // Missing Local State (e.g. Brave not configured) only injects --new-window.
        let brave = make_client(
            "brave-browser",
            1,
            [0, 0],
            [1280, 800],
            false,
            0,
            "brave",
            vec![],
            None,
        );
        assert_eq!(
            build_launch_command_with_config_dir(&brave, Some(tmp.path())),
            vec!["brave", "--new-window"]
        );
    }

    // ── Test: build_dispatch_commands produces correct sequence ──────────────

    #[test]
    fn test_build_dispatch_commands() {
        let client = make_client(
            "obsidian",
            3,
            [50, 100],
            [1200, 900],
            true, // floating
            0,
            "obsidian",
            vec![],
            None,
        );

        let cmds = build_dispatch_commands(&client);

        // Must start with exec.
        assert!(cmds[0].starts_with("exec "), "first command must be exec");
        // Workspace move must come before resize/move.
        let ws_idx = cmds
            .iter()
            .position(|c| c.starts_with("movetoworkspacesilent"))
            .unwrap();
        let resize_idx = cmds
            .iter()
            .position(|c| c.starts_with("resizewindowpixel"))
            .unwrap();
        let move_idx = cmds
            .iter()
            .position(|c| c.starts_with("movewindowpixel"))
            .unwrap();
        assert!(ws_idx < resize_idx, "workspace move must precede resize");
        assert!(resize_idx < move_idx, "resize must precede position move");

        // Workspace number must appear in the movetoworkspacesilent command.
        assert!(
            cmds[ws_idx].contains("3"),
            "workspace 3 must appear in dispatch; got: {}",
            cmds[ws_idx]
        );
        // Floating togglefloating must precede resize/move.
        let float_idx = cmds
            .iter()
            .position(|c| c.starts_with("togglefloating"))
            .expect("floating client should have togglefloating dispatch");
        assert!(
            ws_idx < float_idx && float_idx < resize_idx,
            "togglefloating must occur after workspace move and before resize"
        );

        // fullscreen=0 means no fullscreen dispatch.
        assert!(
            !cmds.iter().any(|c| c.starts_with("fullscreen")),
            "non-fullscreen client should not have fullscreen dispatch"
        );
    }

    #[test]
    fn test_build_dispatch_commands_tiled_skips_pixel_geometry() {
        let client = make_client(
            "kitty",
            21,
            [5541, 576],
            [1668, 1408],
            false, // tiled
            0,
            "kitty",
            vec![],
            None,
        );

        let cmds = build_dispatch_commands(&client);
        assert_eq!(cmds.len(), 2);
        assert!(cmds[0].starts_with("exec "));
        assert!(cmds[1].starts_with("movetoworkspacesilent 21,"));
    }

    // ── Test: skips client when binary is missing ────────────────────────────

    #[test]
    fn test_restore_skips_missing_binary() {
        let client = make_client(
            "nonexistent_app_xyz",
            1,
            [0, 0],
            [800, 600],
            false,
            0,
            "nonexistent_app_xyz_abc_123", // guaranteed not to exist
            vec![],
            None,
        );
        let session = make_session(vec![client]);
        let config = Config::default();
        let mock = MockHyprctl::new(vec![]);

        let report = restore_session(&session, &mock, &config, false, false, None).unwrap();

        assert_eq!(report.skipped, 1, "missing binary should be skipped");
        assert_eq!(report.restored, 0);
        assert_eq!(report.failed, 0);
        assert!(
            report
                .details
                .iter()
                .any(|d| d.contains("SKIP: binary 'nonexistent_app_xyz_abc_123' not found")),
            "missing binary skip reason should be reported even without verbose; got: {:?}",
            report.details
        );
        // No dispatches should have been sent.
        assert!(mock.dispatches().is_empty());
    }

    // ── Test: skips duplicate class+workspace already running ────────────

    #[test]
    fn test_restore_skips_duplicate_class_workspace() {
        let existing_window = HyprClient {
            address: "0xexisting".to_string(),
            class: "kitty".to_string(),
            title: "kitty".to_string(),
            workspace: crate::hyprctl::HyprWorkspace {
                id: 1,
                name: "1".to_string(),
            },
            monitor: 0,
            at: [0, 0],
            size: [800, 600],
            floating: false,
            fullscreen: 0,
            focus_history_id: 0,
            pid: 9999,
        };

        // First get_clients() call returns the existing window (duplicate check).
        // Subsequent calls would also return it (mock clamps to last state).
        let mock = MockHyprctl::new(vec![vec![existing_window]]);

        let client = make_client(
            "kitty",
            1,
            [0, 0],
            [800, 600],
            false,
            0,
            "kitty",
            vec![],
            None,
        );
        let session = make_session(vec![client]);
        let config = Config::default();

        let report = restore_session(&session, &mock, &config, false, true, None).unwrap();

        assert_eq!(report.skipped, 1, "duplicate should be skipped");
        assert_eq!(report.restored, 0);
        assert_eq!(report.failed, 0);
        assert!(
            report
                .details
                .iter()
                .any(|d| d.contains("SKIP: kitty already on ws=1")),
            "details should mention the skipped duplicate; got: {:?}",
            report.details
        );
        // No dispatches should have been sent.
        assert!(mock.dispatches().is_empty());
    }

    // ── Test: dry-run does NOT skip duplicates ──────────────────────────

    #[test]
    fn test_restore_dry_run_ignores_duplicates() {
        let existing_window = HyprClient {
            address: "0xexisting".to_string(),
            class: "kitty".to_string(),
            title: "kitty".to_string(),
            workspace: crate::hyprctl::HyprWorkspace {
                id: 1,
                name: "1".to_string(),
            },
            monitor: 0,
            at: [0, 0],
            size: [800, 600],
            floating: false,
            fullscreen: 0,
            focus_history_id: 0,
            pid: 9999,
        };

        // Even though the existing window matches, dry-run should ignore it.
        let mock = MockHyprctl::new(vec![vec![existing_window]]);

        let client = make_client(
            "kitty",
            1,
            [0, 0],
            [800, 600],
            false,
            0,
            "kitty",
            vec![],
            None,
        );
        let session = make_session(vec![client]);
        let config = Config::default();

        let report = restore_session(&session, &mock, &config, true, true, None).unwrap();

        assert_eq!(report.restored, 1, "dry-run should not skip duplicates");
        assert_eq!(report.skipped, 0);
        assert_eq!(report.failed, 0);
        // No real dispatches in dry-run.
        assert!(mock.dispatches().is_empty());
    }

    // ── Test: partial duplicates — restore only the missing count ────────

    #[test]
    fn test_restore_partial_duplicate_restores_missing() {
        // 2 existing "testapp" windows on ws=5.
        let existing = vec![
            HyprClient {
                address: "0xaaa".to_string(),
                class: "testapp".to_string(),
                title: "testapp".to_string(),
                workspace: crate::hyprctl::HyprWorkspace {
                    id: 5,
                    name: "5".to_string(),
                },
                monitor: 0,
                at: [0, 0],
                size: [800, 600],
                floating: false,
                fullscreen: 0,
                focus_history_id: 0,
                pid: 1001,
            },
            HyprClient {
                address: "0xbbb".to_string(),
                class: "testapp".to_string(),
                title: "testapp".to_string(),
                workspace: crate::hyprctl::HyprWorkspace {
                    id: 5,
                    name: "5".to_string(),
                },
                monitor: 0,
                at: [100, 0],
                size: [800, 600],
                floating: false,
                fullscreen: 0,
                focus_history_id: 0,
                pid: 1002,
            },
        ];

        let mock = MockHyprctl::new(vec![existing]);

        // Session wants 3 "testapp" on ws=5 with a nonexistent binary.
        let clients: Vec<SessionClient> = (0..3)
            .map(|i| {
                make_client(
                    "testapp",
                    5,
                    [i * 100, 0],
                    [800, 600],
                    false,
                    0,
                    "nonexistent_binary_xyz_123",
                    vec![],
                    None,
                )
            })
            .collect();

        let session = make_session(clients);
        let config = Config::default();

        let report = restore_session(&session, &mock, &config, false, true, None).unwrap();

        // 2 skipped as duplicates, 1 skipped as binary-not-found → total 3.
        assert_eq!(
            report.skipped, 3,
            "expected 3 skipped; got {}",
            report.skipped
        );
        assert_eq!(report.restored, 0);
        assert_eq!(report.failed, 0);

        // Exactly 2 detail lines should mention "already on ws=".
        let dup_msgs: Vec<_> = report
            .details
            .iter()
            .filter(|d| d.contains("SKIP: testapp already on ws=5"))
            .collect();
        assert_eq!(
            dup_msgs.len(),
            2,
            "expected 2 duplicate-skip messages; got {:?}",
            report.details
        );

        // Exactly 1 detail line should mention "binary".
        let bin_msgs: Vec<_> = report
            .details
            .iter()
            .filter(|d| d.contains("binary"))
            .collect();
        assert_eq!(
            bin_msgs.len(),
            1,
            "expected 1 binary-not-found message; got {:?}",
            report.details
        );

        // No dispatches should have been sent.
        assert!(mock.dispatches().is_empty());
    }

    // ── Test: restore brave by profile in dry-run mode ───────────────────

    #[test]
    fn test_restore_brave_by_profile_dry_run() {
        let session = Session {
            name: "test".to_string(),
            created_at: Utc::now(),
            hyprland_version: "0.54.1".to_string(),
            workspace: None,
            monitor: None,
            monitors: vec![],
            clients: vec![
                make_client(
                    "brave-browser",
                    1,
                    [0, 0],
                    [800, 600],
                    false,
                    0,
                    "brave",
                    vec![],
                    None,
                ),
                make_client(
                    "brave-browser",
                    8,
                    [0, 0],
                    [800, 600],
                    false,
                    0,
                    "brave",
                    vec![],
                    None,
                ),
                make_client(
                    "kitty",
                    4,
                    [0, 0],
                    [800, 600],
                    false,
                    0,
                    "kitty",
                    vec![],
                    None,
                ),
            ],
            brave_profiles: vec![
                BraveProfile {
                    directory: "Default".to_string(),
                    name: "Credifit".to_string(),
                },
                BraveProfile {
                    directory: "Profile 1".to_string(),
                    name: "LinkPJ".to_string(),
                },
            ],
        };

        let mut apps = HashMap::new();
        apps.insert(
            "brave-browser".to_string(),
            AppConfig {
                binary: Some("brave".to_string()),
                capture_cwd: None,
                capture_last_command: None,
                hint_template: None,
                profile_workspaces: Some(HashMap::from([
                    ("Default".to_string(), 1),
                    ("Profile 1".to_string(), 6),
                ])),
                default_workspace: Some(1),
            },
        );

        let config = Config {
            general: GeneralConfig::default(),
            filters: FilterConfig::default(),
            apps,
        };

        let mock = MockHyprctl::new(vec![]);
        let report = restore_session(&session, &mock, &config, true, true, None).unwrap();

        // 2 profiles restored + 1 kitty = 3 restored
        assert_eq!(
            report.restored, 3,
            "should restore 2 profiles + 1 kitty; got details: {:?}",
            report.details
        );

        // Brave individual windows should NOT appear in details (they were skipped)
        let brave_individual: Vec<_> = report
            .details
            .iter()
            .filter(|d| d.contains("[dry-run] ws=") && d.contains("brave"))
            .collect();
        assert!(
            brave_individual.is_empty(),
            "individual brave windows should be skipped; got: {:?}",
            brave_individual
        );

        // Profile entries should appear
        assert!(
            report.details.iter().any(|d| d.contains("Credifit")),
            "should have Credifit profile; got: {:?}",
            report.details
        );
        assert!(
            report.details.iter().any(|d| d.contains("LinkPJ")),
            "should have LinkPJ profile; got: {:?}",
            report.details
        );

        // Kitty should still be present
        assert!(
            report.details.iter().any(|d| d.contains("kitty")),
            "kitty should be restored normally; got: {:?}",
            report.details
        );
    }

    // ── Test: unmapped profile uses default_workspace fallback ──────────

    #[test]
    fn test_restore_brave_profile_uses_default_workspace() {
        let session = Session {
            name: "test".to_string(),
            created_at: Utc::now(),
            hyprland_version: "0.54.1".to_string(),
            workspace: None,
            monitor: None,
            monitors: vec![],
            clients: vec![],
            brave_profiles: vec![BraveProfile {
                directory: "Profile 9".to_string(),
                name: "Unmapped".to_string(),
            }],
        };

        let mut apps = HashMap::new();
        apps.insert(
            "brave-browser".to_string(),
            AppConfig {
                binary: Some("brave".to_string()),
                capture_cwd: None,
                capture_last_command: None,
                hint_template: None,
                profile_workspaces: Some(HashMap::from([("Default".to_string(), 1)])),
                default_workspace: Some(3),
            },
        );

        let config = Config {
            general: GeneralConfig::default(),
            filters: FilterConfig {
                ignore_classes: vec![],
            },
            apps,
        };

        let mock = MockHyprctl::new(vec![]);
        let report = restore_session(&session, &mock, &config, true, true, None).unwrap();

        assert_eq!(report.restored, 1);
        // Should use default_workspace=3 since "Profile 9" has no mapping
        assert!(
            report.details.iter().any(|d| d.contains("ws=3")),
            "unmapped profile should use default_workspace=3; got: {:?}",
            report.details
        );
    }

    // ── Test: without profiles, brave windows restore individually ───────

    #[test]
    fn test_restore_brave_without_profiles_falls_back() {
        // Session WITHOUT brave_profiles — should restore brave windows normally
        let session = Session {
            name: "test".to_string(),
            created_at: Utc::now(),
            hyprland_version: "0.54.1".to_string(),
            workspace: None,
            monitor: None,
            monitors: vec![],
            clients: vec![make_client(
                "brave-browser",
                1,
                [0, 0],
                [800, 600],
                false,
                0,
                "brave",
                vec![],
                None,
            )],
            brave_profiles: vec![], // no profiles
        };

        let config = Config::default();
        let mock = MockHyprctl::new(vec![]);
        let report = restore_session(&session, &mock, &config, true, true, None).unwrap();

        // Without profiles, brave windows are restored individually
        assert_eq!(report.restored, 1);
        assert!(report
            .details
            .iter()
            .any(|d| d.contains("[dry-run]") && d.contains("brave")));
    }

    // ── Test: single-workspace session restores only that workspace's Brave profiles ──

    #[test]
    fn test_restore_single_workspace_filters_brave_profiles() {
        let session = Session {
            name: "ws6".to_string(),
            created_at: Utc::now(),
            hyprland_version: "0.54.1".to_string(),
            workspace: Some(6),
            monitor: Some("DP-1".to_string()),
            monitors: vec![],
            clients: vec![
                make_client(
                    "brave-browser",
                    6,
                    [0, 0],
                    [800, 600],
                    false,
                    0,
                    "brave",
                    vec![],
                    None,
                ),
                make_client(
                    "kitty",
                    6,
                    [800, 0],
                    [800, 600],
                    false,
                    0,
                    "kitty",
                    vec![],
                    None,
                ),
            ],
            brave_profiles: vec![
                BraveProfile {
                    directory: "Default".to_string(),
                    name: "Credifit".to_string(),
                },
                BraveProfile {
                    directory: "Profile 1".to_string(),
                    name: "LinkPJ".to_string(),
                },
            ],
        };

        let mut apps = HashMap::new();
        apps.insert(
            "brave-browser".to_string(),
            AppConfig {
                binary: Some("brave".to_string()),
                capture_cwd: None,
                capture_last_command: None,
                hint_template: None,
                profile_workspaces: Some(HashMap::from([
                    ("Default".to_string(), 1),
                    ("Profile 1".to_string(), 6),
                ])),
                default_workspace: Some(1),
            },
        );

        let config = Config {
            general: GeneralConfig::default(),
            filters: FilterConfig::default(),
            apps,
        };

        let mock = MockHyprctl::new(vec![]);
        let report = restore_session(&session, &mock, &config, true, true, None).unwrap();

        assert_eq!(report.restored, 2, "should restore Profile 1 + kitty");
        assert!(report.details.iter().any(|d| d.contains("LinkPJ")));
        assert!(!report.details.iter().any(|d| d.contains("Credifit")));
        assert!(report.details.iter().any(|d| d.contains("kitty")));
    }

    // ── BSP tiled layout reconstruction tests ───────────────────────────

    #[test]
    fn test_bsp_tree_quad_grid() {
        // Real 2x2 quad geometry from Hyprland (DP-3 3440x1440 with gaps).
        let tl = make_client("sublime_text", 22, [3856, 576], [1669, 696], false, 0, "subl", vec![], None);
        let tr = make_client("google-chrome", 22, [5541, 576], [1668, 696], false, 0, "chrome", vec![], None);
        let bl = make_client("org.gnome.Console", 22, [3856, 1288], [1669, 696], false, 0, "kgx", vec![], None);
        let br = make_client("org.gnome.Console", 22, [5541, 1288], [1668, 696], false, 0, "kgx", vec![], None);

        let refs = vec![&tl, &tr, &bl, &br];
        let tree = build_bsp_tree(&refs).expect("should build tree");

        // A symmetric 2x2 quad can be decomposed either as Vertical(Horiz, Horiz)
        // or Horizontal(Vert, Vert) — both produce the exact same 2x2 grid.
        match tree {
            BspNode::Split {
                axis: SplitAxis::Vertical,
                ratio,
                first,
                second,
            } => {
                assert!((ratio - 1.0).abs() < 0.05, "expected ~1.0 ratio, got {ratio}");
                match (*first, *second) {
                    (
                        BspNode::Split {
                            axis: SplitAxis::Horizontal,
                            first: f1,
                            second: f2,
                            ..
                        },
                        BspNode::Split {
                            axis: SplitAxis::Horizontal,
                            first: s1,
                            second: s2,
                            ..
                        },
                    ) => {
                        assert_eq!(first_leaf(&f1).class, "sublime_text");
                        assert_eq!(first_leaf(&f2).at, [3856, 1288]);
                        assert_eq!(first_leaf(&s1).class, "google-chrome");
                        assert_eq!(first_leaf(&s2).at, [5541, 1288]);
                    }
                    other => panic!("expected two horizontal sub-splits; got {other:?}"),
                }
            }
            BspNode::Split {
                axis: SplitAxis::Horizontal,
                ratio,
                first,
                second,
            } => {
                assert!((ratio - 1.0).abs() < 0.05, "expected ~1.0 ratio, got {ratio}");
                match (*first, *second) {
                    (
                        BspNode::Split {
                            axis: SplitAxis::Vertical,
                            first: f1,
                            second: f2,
                            ..
                        },
                        BspNode::Split {
                            axis: SplitAxis::Vertical,
                            first: s1,
                            second: s2,
                            ..
                        },
                    ) => {
                        assert_eq!(first_leaf(&f1).class, "sublime_text");
                        assert_eq!(first_leaf(&f2).class, "google-chrome");
                        assert_eq!(first_leaf(&s1).at, [3856, 1288]);
                        assert_eq!(first_leaf(&s2).at, [5541, 1288]);
                    }
                    other => panic!("expected two vertical sub-splits; got {other:?}"),
                }
            }
            other => panic!("expected split root; got {other:?}"),
        }
    }

    #[test]
    fn test_bsp_tree_asymmetric_left_plus_stacked_right() {
        // Left 70% full height, Right 30% split top/bottom.
        let left = make_client("editor", 1, [0, 0], [1400, 1000], false, 0, "editor", vec![], None);
        let rt = make_client("term1", 1, [1410, 0], [590, 495], false, 0, "kitty", vec![], None);
        let rb = make_client("term2", 1, [1410, 505], [590, 495], false, 0, "kitty", vec![], None);

        let refs = vec![&left, &rt, &rb];
        let tree = build_bsp_tree(&refs).expect("should build tree");

        match tree {
            BspNode::Split {
                axis: SplitAxis::Vertical,
                ratio,
                first,
                second,
            } => {
                assert!(
                    (ratio - 1.4).abs() < 0.05,
                    "expected ~1.40 ratio for 70/30 split, got {ratio}"
                );
                assert!(matches!(*first, BspNode::Leaf(c) if c.class == "editor"));
                assert!(matches!(
                    *second,
                    BspNode::Split {
                        axis: SplitAxis::Horizontal,
                        ..
                    }
                ));
            }
            other => panic!("expected vertical split; got {other:?}"),
        }
    }

    #[test]
    fn test_restore_quad_dry_run_emits_preselects() {
        let session = make_session(vec![
            make_client("sublime_text", 22, [3856, 576], [1669, 696], false, 0, "subl", vec![], None),
            make_client("google-chrome", 22, [5541, 576], [1668, 696], false, 0, "chrome", vec![], None),
            make_client("org.gnome.Console", 22, [3856, 1288], [1669, 696], false, 0, "kgx", vec![], None),
            make_client("org.gnome.Console", 22, [5541, 1288], [1668, 696], false, 0, "kgx", vec![], None),
        ]);

        let mock = MockHyprctl::new(vec![]);
        let report = restore_session(&session, &mock, &Config::default(), true, true, None).unwrap();

        assert_eq!(report.restored, 4);
        let preselect_r_count = report
            .details
            .iter()
            .filter(|d| d.contains("layoutmsg preselect r"))
            .count();
        let preselect_d_count = report
            .details
            .iter()
            .filter(|d| d.contains("layoutmsg preselect d"))
            .count();
        assert!(
            (preselect_r_count == 1 && preselect_d_count == 2)
                || (preselect_r_count == 2 && preselect_d_count == 1),
            "quad dry-run must emit 1x+2x orthogonal preselects; got r={preselect_r_count}, d={preselect_d_count}, details: {:?}",
            report.details
        );
    }

    #[test]
    fn test_restore_remaps_workspace_and_monitor_dry_run() {
        let mut session = make_session(vec![make_client(
            "kitty",
            11,
            [0, 0],
            [800, 600],
            false,
            0,
            "kitty",
            vec![],
            None,
        )]);
        session.workspace = Some(11);
        session.monitor = Some("DP-3".to_string());

        let target = WorkspaceSpec {
            monitor: "DP-3".to_string(),
            id: 1,
        };
        let mock = MockHyprctl::new(vec![]);
        let report =
            restore_session(&session, &mock, &Config::default(), true, true, Some(&target))
                .unwrap();

        assert_eq!(report.restored, 1);
        assert!(
            report
                .details
                .iter()
                .any(|d| d.contains("moveworkspacetomonitor 1 DP-3")),
            "should bind remapped workspace to target monitor; got: {:?}",
            report.details
        );
        assert!(
            report
                .details
                .iter()
                .any(|d| d.contains("movetoworkspacesilent 1,address:0xNEW")),
            "should remap client from saved ws=11 to target ws=1; got: {:?}",
            report.details
        );
    }
}
