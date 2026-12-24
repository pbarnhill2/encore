//! The on-disk shape of a saved layout.

use crate::browser::{self, BrowserWindow};
use crate::desktop::DesktopLaunch;
use crate::terminal::{self, TerminalKind};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Current schema version. Bump when the shape changes incompatibly.
pub const SCHEMA: u32 = 1;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Layout {
    pub schema: u32,
    pub name: String,
    pub saved_at: DateTime<Utc>,
    pub monitors: Vec<MonitorInfo>,
    pub windows: Vec<WindowEntry>,
    /// Optional shell command executed after restoring or switching into this layout.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on_enter: Option<String>,
    /// Optional shell command executed before switching away from this layout.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on_leave: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MonitorInfo {
    pub id: i32,
    pub name: String,
    pub width: i32,
    pub height: i32,
    pub x: i32,
    pub y: i32,
    pub scale: f32,
    pub transform: i32,
    /// Active workspace on this monitor at capture. Absent in layouts saved
    /// before it was recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_workspace_id: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_workspace_name: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub focused: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct WindowEntry {
    pub class: String,
    pub initial_class: String,
    pub title: String,
    pub workspace_id: i32,
    pub workspace_name: String,
    /// Monitor name (e.g. `DP-1`), resolved from the numeric id at capture.
    pub monitor: String,
    pub floating: bool,
    pub pinned: bool,
    pub fullscreen: i32,
    pub at: [i32; 2],
    pub size: [i32; 2],
    pub pid: i32,
    /// How to relaunch this window. Derived from `/proc/<pid>` at capture;
    /// editable afterwards from the UI.
    pub launch: Launch,
    /// Windows another entry already relaunches (e.g. a second normal window
    /// of a browser, which the browser's session restore brings back). They
    /// are not launched again; recorded for the UI only.
    #[serde(default)]
    pub secondary: bool,
    /// Set from the UI to skip this window on restore without deleting it.
    #[serde(default)]
    pub disabled: bool,
    /// Tiled layout of the window's workspace at capture (`dwindle`,
    /// `master`, ...). Restore only rebuilds the tiling of dwindle
    /// workspaces. Absent in layouts saved before it was recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tiled_layout: Option<String>,
    /// Hyprland tab-group identifier (1-based within the layout) when this
    /// window belonged to a multi-window group at capture.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<u32>,
    /// 0-based tab order inside [`Self::group`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_index: Option<usize>,
    /// 0-based creation order among non-terminal windows sharing the same
    /// recorded process and class (derived from Hyprland's `stableId`). Used
    /// to disambiguate duplicate-title windows (such as two browser windows
    /// open to the same Inbox tab) on restore.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_order: Option<u32>,
}

/// Stable, filesystem-safe key identifying a connected monitor topology
/// (sorted unique monitor names joined with `_`, e.g. `DP-1_eDP-1`).
pub fn monitor_profile_key_from_names<'a>(names: impl IntoIterator<Item = &'a str>) -> Option<String> {
    let mut parts: Vec<String> = names
        .into_iter()
        .map(|raw| {
            raw.chars()
                .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
                .collect::<String>()
        })
        .filter(|s| !s.is_empty())
        .collect();
    if parts.is_empty() {
        return None;
    }
    parts.sort();
    parts.dedup();
    let mut joined = parts.join("_");
    if joined.len() > 52 {
        joined.truncate(52);
    }
    Some(joined)
}

/// Stable monitor profile key derived from a layout's recorded monitors.
pub fn monitor_profile_key(monitors: &[MonitorInfo]) -> Option<String> {
    monitor_profile_key_from_names(monitors.iter().map(|m| m.name.as_str()))
}

impl WindowEntry {
    /// Environment the relaunch sets: what capture recorded, plus, for a
    /// normal Chromium-family browser window, `CHROME_DESKTOP` from the
    /// window's class when it was not recorded (layouts saved before the
    /// environment was, or a browser started without its launcher). On
    /// Wayland that variable decides the class of the browser's windows.
    pub fn effective_env(&self) -> BTreeMap<String, String> {
        let mut env = self.launch.env.clone();
        if let Some(b) = &self.launch.browser {
            if let Some((k, v)) = browser::desktop_env(&self.class, b) {
                env.entry(k.to_string()).or_insert(v);
            }
        }
        env
    }

    /// Shell command that relaunches this window, with [`Self::effective_env`].
    /// Restore and the UI both use this.
    pub fn shell_command(&self) -> Option<String> {
        self.launch.shell_command_with_env(&self.effective_env())
    }

    /// Shell command for live restore: if the recorded working directory no
    /// longer exists on disk, falls back to launching without `cd` so a
    /// deleted project folder never aborts the launch.
    pub fn restore_command(&self) -> Option<String> {
        let env = self.effective_env();
        if self.launch.command.is_none()
            && !self.launch.desktop.as_ref().is_some_and(|d| d.relaunch)
        {
            if let Some(cwd) = self.launch.effective_cwd() {
                if !std::path::Path::new(cwd).is_dir() {
                    let mut fallback = self.launch.clone();
                    fallback.cwd = None;
                    if let Some(t) = &mut fallback.terminal {
                        t.shell_cwd = None;
                    }
                    return fallback.shell_command_with_env(&env);
                }
            }
        }
        self.launch.shell_command_with_env(&env)
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Launch {
    /// argv as read from `/proc/<pid>/cmdline`. Empty when the process was gone.
    pub argv: Vec<String>,
    /// Working directory from `/proc/<pid>/cwd`, if readable.
    pub cwd: Option<String>,
    /// Optional override. When set, this exact shell command is used instead
    /// of `argv`/`cwd`.
    #[serde(default)]
    pub command: Option<String>,
    /// Set for terminal emulators: what ran inside the terminal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal: Option<TerminalHint>,
    /// Set for windows of Chromium-family browsers, whose process is shared by
    /// all windows: what this particular window is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub browser: Option<BrowserWindow>,
    /// Environment variables from the process that the relaunch sets again
    /// (only those in [`crate::capture::CAPTURED_ENV`]). Absent in layouts
    /// saved before it was recorded.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    /// The app's desktop entry, and whether to relaunch through it instead
    /// of `argv` (AppImages, Flatpaks, Steam; see [`crate::desktop`]).
    /// Absent when no entry matched and in layouts saved before it was
    /// recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub desktop: Option<DesktopLaunch>,
    /// Set by capture on a `secondary` window of an app that can be asked
    /// for another window (see [`crate::new_window`]): the relaunch runs
    /// this instead of `argv`, after the process's first window is up.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_window: Option<NewWindow>,
    /// Active local Herdr (`herdr-core` / `hc`) pane sessions captured on a
    /// `herdr-app` window so interactive agents/programs resume inside their
    /// recovered tabs after reboot or power loss.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub herdr: Option<HerdrHint>,
}

/// Active local Herdr pane sessions attached to a `herdr-app` window.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HerdrHint {
    pub panes: Vec<HerdrPane>,
}

/// One local Herdr terminal pane with a resumable interactive session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HerdrPane {
    /// Stable local Herdr terminal address (e.g. `t12`).
    pub address: String,
    /// Human-readable Space / Tab label from Herdr (e.g. `encore / 1`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub where_label: Option<String>,
    /// Working directory of the pane's foreground process at capture.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    /// Foreground program name (e.g. `agy`, `claude`, `codex`).
    pub program: String,
    /// Idempotent command sent via `hc send` on restore when the pane is idle.
    pub resume_command: String,
    /// Skip resuming this specific pane on restore.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub disabled: bool,
}

/// A command that asks an app for one more window.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NewWindow {
    /// e.g. `["nautilus", "--new-window"]`. Opens a plain new window: what
    /// the window showed is not known per window at capture.
    pub argv: Vec<String>,
}

/// What ran inside a terminal window at capture.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TerminalHint {
    pub kind: TerminalKind,
    /// Working directory of the shell in the terminal's pty. The relaunch
    /// opens the terminal here instead of where the terminal itself started.
    /// `None` when the shell could not be told apart from those of other
    /// windows of the same terminal process.
    #[serde(default)]
    pub shell_cwd: Option<String>,
    /// Name of the shell (the pty's session leader), e.g. `bash`.
    #[serde(default)]
    pub shell: Option<String>,
    /// The program in the pty's foreground, when it is not the shell.
    /// Always recorded; relaunched only with `relaunch_foreground`.
    #[serde(default)]
    pub foreground: Option<ForegroundProcess>,
    /// Relaunch `foreground` inside the terminal. Set at capture from the
    /// config's `relaunch_foreground` allowlist.
    #[serde(default)]
    pub relaunch_foreground: bool,
    /// Detected terminal multiplexer session (e.g. `tmux:work` or
    /// `zellij:dev`) when a multiplexer client was in the foreground.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub multiplexer: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForegroundProcess {
    /// File name of argv[0] (or the kernel's `comm`), e.g. `nvim`.
    pub name: String,
    pub argv: Vec<String>,
    #[serde(default)]
    pub cwd: Option<String>,
}

impl Launch {
    /// The argv a relaunch runs: `argv`, adjusted per window for terminals
    /// (shell directory, optional foreground program) and browsers (this
    /// window's `--app=`, or none for a normal window), or the app's
    /// new-window command.
    pub fn effective_argv(&self) -> Vec<String> {
        if let Some(n) = &self.new_window {
            return n.argv.clone();
        }
        if let Some(t) = &self.terminal {
            let run = t
                .foreground
                .as_ref()
                .filter(|_| t.relaunch_foreground)
                .map(|f| f.argv.as_slice());
            return terminal::relaunch_argv(t.kind, &self.argv, t.shell_cwd.as_deref(), run);
        }
        if let Some(b) = &self.browser {
            return browser::relaunch_argv(&self.argv, b);
        }
        self.argv.clone()
    }

    /// Directory the relaunch starts in.
    pub fn effective_cwd(&self) -> Option<&str> {
        self.terminal
            .as_ref()
            .and_then(|t| t.shell_cwd.as_deref())
            .or(self.cwd.as_deref())
    }

    /// Shell command that recreates the process with the recorded `env`, or
    /// `None` if we know nothing. See [`WindowEntry::shell_command`], which
    /// restore and the UI use.
    pub fn shell_command(&self) -> Option<String> {
        self.shell_command_with_env(&self.env)
    }

    /// Shell command that recreates the process with `env` set. This is the
    /// one place a captured window becomes a command. An override in
    /// `command` is used as it is, without `env`; then a desktop entry
    /// marked `relaunch`, also without `env`; then `argv`.
    pub fn shell_command_with_env(&self, env: &BTreeMap<String, String>) -> Option<String> {
        if let Some(cmd) = &self.command {
            return Some(cmd.clone());
        }
        // A secondary window's new-window command takes precedence over a
        // desktop entry marked `relaunch` (e.g. a D-Bus-activated or Flatpak
        // secondary window), since `new_window` explicitly opens a new window.
        if self.new_window.is_none() {
            // Through the desktop entry: the entry is the app's launcher and
            // sets up its own environment, so `env` is not applied.
            if let Some(cmd) = self
                .desktop
                .as_ref()
                .filter(|d| d.relaunch)
                .and_then(DesktopLaunch::shell_command)
            {
                return Some(cmd);
            }
        }
        let argv = self.effective_argv();
        if argv.is_empty() {
            return None;
        }
        let mut exec = argv
            .iter()
            .map(|a| shell_quote(a))
            .collect::<Vec<_>>()
            .join(" ");
        // `K=v exec cmd` exports K to cmd. Only the value may be quoted: a
        // quoted `'K=v'` is a command name, not an assignment.
        let assignments: Vec<String> = env
            .iter()
            .filter(|(k, _)| is_env_name(k))
            .map(|(k, v)| format!("{k}={}", shell_quote(v)))
            .collect();
        if !assignments.is_empty() {
            exec = format!("{} exec {exec}", assignments.join(" "));
        } else if self.effective_cwd().is_some() {
            exec = format!("exec {exec}");
        }
        Some(match self.effective_cwd() {
            Some(cwd) => format!("cd {} && {exec}", shell_quote(cwd)),
            None => exec,
        })
    }
}

/// Whether `s` can be assigned in sh: a letter or `_`, then letters,
/// digits and `_`.
fn is_env_name(s: &str) -> bool {
    let mut chars = s.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Quote a string for POSIX sh.
pub fn shell_quote(s: &str) -> String {
    if !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_./=:,+@%".contains(c))
    {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', "'\\''"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::browser::UrlSource;

    /// A window as written by the first released capture (schema 1, before
    /// `terminal`/`browser` existed and with `secondary`/`disabled` absent).
    const OLD_LAYOUT: &str = r#"{
      "schema": 1,
      "name": "last",
      "saved_at": "2026-11-01T10:00:00Z",
      "monitors": [{"id": 0, "name": "DP-1", "width": 2560, "height": 1440, "x": 0, "y": 0, "scale": 1.0, "transform": 0}],
      "windows": [{
        "class": "Alacritty", "initial_class": "Alacritty", "title": "~",
        "workspace_id": 1, "workspace_name": "1", "monitor": "DP-1",
        "floating": false, "pinned": false, "fullscreen": 0,
        "at": [0, 0], "size": [100, 100], "pid": 5102,
        "launch": {"argv": ["alacritty", "--working-directory=/home/u"], "cwd": "/home/u"}
      }]
    }"#;

    #[test]
    fn old_layout_deserializes_unchanged() {
        let layout: Layout = serde_json::from_str(OLD_LAYOUT).unwrap();
        let w = &layout.windows[0];
        assert!(
            !w.secondary
                && !w.disabled
                && w.tiled_layout.is_none()
                && w.window_order.is_none()
        );
        assert!(
            w.launch.terminal.is_none() && w.launch.browser.is_none() && w.launch.command.is_none()
        );
        assert_eq!(
            w.launch.shell_command().as_deref(),
            Some("cd /home/u && exec alacritty --working-directory=/home/u")
        );
    }

    #[test]
    fn new_fields_round_trip_and_stay_out_when_unset() {
        let mut layout: Layout = serde_json::from_str(OLD_LAYOUT).unwrap();
        let plain = serde_json::to_string(&layout).unwrap();
        assert!(
            !plain.contains("\"terminal\"")
                && !plain.contains("\"browser\"")
                && !plain.contains("tiled_layout")
                && !plain.contains("window_order")
        );
        layout.windows[0].tiled_layout = Some("dwindle".into());
        layout.windows[0].window_order = Some(2);
        let back: Layout = serde_json::from_str(&serde_json::to_string(&layout).unwrap()).unwrap();
        assert_eq!(back.windows[0].tiled_layout.as_deref(), Some("dwindle"));
        assert_eq!(back.windows[0].window_order, Some(2));
        layout.windows[0].tiled_layout = None;
        layout.windows[0].window_order = None;

        layout.windows[0].launch.terminal = Some(TerminalHint {
            kind: TerminalKind::Alacritty,
            shell_cwd: Some("/home/u/p".into()),
            shell: Some("bash".into()),
            foreground: Some(ForegroundProcess {
                name: "nvim".into(),
                argv: vec!["nvim".into()],
                cwd: None,
            }),
            relaunch_foreground: false,
            multiplexer: None,
        });
        let mut second = layout.windows[0].clone();
        second.launch.terminal = None;
        second.launch.browser = Some(BrowserWindow::WebApp {
            url: "https://x.com/".into(),
            url_source: UrlSource::Desktop,
            profile: None,
        });
        layout.windows.push(second);
        let json = serde_json::to_string_pretty(&layout).unwrap();
        assert!(json.contains("\"kind\": \"alacritty\"") && json.contains("\"kind\": \"web_app\""));
        let back: Layout = serde_json::from_str(&json).unwrap();
        assert_eq!(
            back.windows[0].launch.terminal,
            layout.windows[0].launch.terminal
        );
        assert_eq!(
            back.windows[1].launch.browser,
            layout.windows[1].launch.browser
        );
    }

    fn chromium_argv() -> Vec<String> {
        vec![
            "/usr/lib/chromium/chromium".into(),
            "--ozone-platform=wayland".into(),
        ]
    }

    #[test]
    fn old_browser_window_gets_desktop_env_from_class() {
        // A normal browser window saved before `env` was recorded.
        let json = OLD_LAYOUT.replace(
            r#""launch": {"argv": ["alacritty", "--working-directory=/home/u"], "cwd": "/home/u"}"#,
            r#""launch": {"argv": ["/usr/lib/chromium/chromium", "--ozone-platform=wayland"], "cwd": "/home/u", "browser": {"kind": "normal"}}"#,
        )
        .replace(r#""class": "Alacritty", "initial_class": "Alacritty""#, r#""class": "chromium", "initial_class": "chromium""#);
        let layout: Layout = serde_json::from_str(&json).unwrap();
        let w = &layout.windows[0];
        assert!(w.launch.env.is_empty());
        assert_eq!(
            w.shell_command().as_deref(),
            Some("cd /home/u && CHROME_DESKTOP=chromium.desktop exec /usr/lib/chromium/chromium --ozone-platform=wayland")
        );
        // The bare launch command stays as recorded.
        assert_eq!(
            w.launch.shell_command().as_deref(),
            Some("cd /home/u && exec /usr/lib/chromium/chromium --ozone-platform=wayland")
        );
    }

    #[test]
    fn recorded_env_is_set_and_wins() {
        let mut w = WindowEntry {
            class: "chromium-browser".into(),
            launch: Launch {
                argv: chromium_argv(),
                browser: Some(BrowserWindow::Normal),
                env: [
                    ("CHROME_DESKTOP", "chromium.desktop"),
                    ("CHROME_VERSION_EXTRA", "Arch Linux"),
                    ("CHROME_WRAPPER", "/usr/bin/chromium"),
                ]
                .into_iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
                ..Default::default()
            },
            ..Default::default()
        };
        assert_eq!(
            w.shell_command().as_deref(),
            Some("CHROME_DESKTOP=chromium.desktop CHROME_VERSION_EXTRA='Arch Linux' CHROME_WRAPPER=/usr/bin/chromium exec /usr/lib/chromium/chromium --ozone-platform=wayland")
        );
        // A web app window of the same process gets the recorded env only.
        w.class = "chrome-x.com__-Default".into();
        w.launch.env.remove("CHROME_DESKTOP");
        w.launch.browser = Some(BrowserWindow::WebApp {
            url: "https://x.com/".into(),
            url_source: UrlSource::Process,
            profile: None,
        });
        assert!(!w.shell_command().unwrap().contains("CHROME_DESKTOP"));
        // Names sh cannot assign are dropped rather than run as a command.
        w.launch.env = [("BAD-NAME".to_string(), "x".to_string())].into();
        assert_eq!(
            w.shell_command().as_deref(),
            Some("/usr/lib/chromium/chromium --ozone-platform=wayland --app=https://x.com/")
        );
    }

    #[test]
    fn env_reaches_the_program() {
        let launch = Launch {
            argv: vec![
                "sh".into(),
                "-c".into(),
                r#"printf '%s|%s' "$CHROME_VERSION_EXTRA" "$PWD""#.into(),
            ],
            cwd: Some("/".into()),
            env: [("CHROME_VERSION_EXTRA".to_string(), "it's Arch".to_string())].into(),
            ..Default::default()
        };
        let cmd = launch.shell_command().unwrap();
        let out = std::process::Command::new("sh")
            .args(["-c", &cmd])
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout), "it's Arch|/");
    }

    #[test]
    fn env_round_trips_and_stays_out_when_empty() {
        let mut layout: Layout = serde_json::from_str(OLD_LAYOUT).unwrap();
        assert!(!serde_json::to_string(&layout).unwrap().contains("\"env\""));
        layout.windows[0]
            .launch
            .env
            .insert("CHROME_DESKTOP".into(), "chromium.desktop".into());
        let back: Layout = serde_json::from_str(&serde_json::to_string(&layout).unwrap()).unwrap();
        assert_eq!(back.windows[0].launch.env, layout.windows[0].launch.env);
    }

    #[test]
    fn new_window_command_round_trips_and_stays_out_when_unset() {
        let mut layout: Layout = serde_json::from_str(OLD_LAYOUT).unwrap();
        assert!(!serde_json::to_string(&layout)
            .unwrap()
            .contains("new_window"));
        let w = &mut layout.windows[0];
        w.secondary = true;
        w.launch.new_window = Some(NewWindow {
            argv: vec!["nautilus".into(), "--new-window".into()],
        });
        let json = serde_json::to_string(&layout).unwrap();
        assert!(json.contains(r#""new_window":{"argv":["nautilus","--new-window"]}"#));
        let back: Layout = serde_json::from_str(&json).unwrap();
        let w = &back.windows[0];
        assert_eq!(w.launch.new_window, layout.windows[0].launch.new_window);
        // It replaces argv; cwd and env stay.
        assert_eq!(
            w.shell_command().as_deref(),
            Some("cd /home/u && exec nautilus --new-window")
        );
        // A command override still wins.
        let mut w = w.clone();
        w.launch.command = Some("nautilus -w /tmp".into());
        assert_eq!(w.shell_command().as_deref(), Some("nautilus -w /tmp"));
    }

    #[test]
    fn command_override_wins() {
        let launch = Launch {
            argv: vec!["alacritty".into()],
            command: Some("foot".into()),
            browser: Some(BrowserWindow::Normal),
            ..Default::default()
        };
        assert_eq!(launch.shell_command().as_deref(), Some("foot"));
        assert_eq!(Launch::default().shell_command(), None);
    }

    fn steam_game() -> DesktopLaunch {
        DesktopLaunch {
            kind: crate::desktop::DesktopKind::SteamGame,
            id: None,
            file: None,
            argv: vec!["steam".into(), "steam://rungameid/570".into()],
            cwd: None,
            terminal: false,
            relaunch: true,
        }
    }

    #[test]
    fn desktop_entry_relaunches_only_when_marked() {
        let mut launch = Launch {
            argv: vec!["/x/game/dota2".into(), "-steam".into()],
            cwd: Some("/x/game".into()),
            env: [("CHROME_DESKTOP".to_string(), "x.desktop".to_string())].into(),
            desktop: Some(steam_game()),
            ..Default::default()
        };
        // Marked: the entry's command, without the recorded cwd and env.
        assert_eq!(
            launch.shell_command().as_deref(),
            Some("steam steam://rungameid/570")
        );
        // Recorded for the UI only: argv as before.
        launch.desktop.as_mut().unwrap().relaunch = false;
        assert_eq!(
            launch.shell_command().as_deref(),
            Some("cd /x/game && CHROME_DESKTOP=x.desktop exec /x/game/dota2 -steam")
        );
        // An empty entry command falls back to argv too.
        launch.desktop = Some(DesktopLaunch {
            argv: Vec::new(),
            ..steam_game()
        });
        assert!(launch
            .shell_command()
            .unwrap()
            .ends_with("/x/game/dota2 -steam"));
        // The override wins over the entry.
        launch.desktop = Some(steam_game());
        launch.command = Some("gamescope -- steam".into());
        assert_eq!(
            launch.shell_command().as_deref(),
            Some("gamescope -- steam")
        );
    }

    #[test]
    fn desktop_round_trips_and_stays_out_when_unset() {
        let mut layout: Layout = serde_json::from_str(OLD_LAYOUT).unwrap();
        assert!(layout.windows[0].launch.desktop.is_none());
        assert!(!serde_json::to_string(&layout).unwrap().contains("desktop"));
        layout.windows[0].launch.desktop = Some(steam_game());
        let json = serde_json::to_string(&layout).unwrap();
        assert!(json.contains(
            r#""desktop":{"kind":"steam_game","argv":["steam","steam://rungameid/570"],"relaunch":true}"#
        ));
        let back: Layout = serde_json::from_str(&json).unwrap();
        assert_eq!(back.windows[0].launch.desktop, Some(steam_game()));
        // `relaunch` absent reads as off.
        let json = json.replace(r#","relaunch":true"#, "");
        let back: Layout = serde_json::from_str(&json).unwrap();
        assert!(!back.windows[0].launch.desktop.as_ref().unwrap().relaunch);
    }

    #[test]
    fn quoting() {
        let launch = Launch {
            argv: vec!["/opt/Grok Bot/grok-bot".into(), "--title=it's".into()],
            cwd: Some("/home/u".into()),
            ..Default::default()
        };
        assert_eq!(
            launch.shell_command().as_deref(),
            Some("cd /home/u && exec '/opt/Grok Bot/grok-bot' '--title=it'\\''s'")
        );
    }

    #[test]
    fn monitor_profile_keys_are_sorted_and_safe() {
        assert_eq!(
            monitor_profile_key_from_names(["eDP-1", "DP-1", "eDP-1"]).as_deref(),
            Some("DP-1_eDP-1")
        );
        assert_eq!(
            monitor_profile_key_from_names(["HDMI-A-1"]).as_deref(),
            Some("HDMI-A-1")
        );
        assert_eq!(monitor_profile_key_from_names([]), None);
    }
}
