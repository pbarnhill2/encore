//! Relaunch the windows of a layout.
//!
//! Each window is launched through Hyprland's `exec` dispatcher with inline
//! window rules (`exec [workspace 3 silent; float; ...] cmd`), so Hyprland
//! itself places the window when it maps. That avoids racing on window events.
//!
//! Exec rules only reach windows whose process carries the launch's
//! `HL_EXEC_RULE_TOKEN` (or, failing that, its pid). An app that hands the
//! launch to an instance that is already running (a browser, a web app while
//! the browser runs, a single-instance terminal) maps its window from that
//! other process, so the rules miss it. For a launch that restore knows is
//! handed off (see below), it installs a temporary named window rule
//! (`hl.window_rule`) matching that entry's initial class, carrying the same
//! placement as its exec rules (see [`handoff_rule_fields`] for what is
//! carried), just before launching, and turns it off once the launch's
//! window has been found or its waits have run out; Hyprland then places the
//! window itself when it maps, on its workspace and never on the one being
//! looked at. Hyprland also turns the rule off by itself after
//! [`HANDOFF_RULE_EXPIRY`] in case encore dies first. As a fallback, for a
//! rule that could not be installed and for hand-offs restore does not know
//! of, it watches for a while after launching for new windows that belong
//! to a launched entry but landed elsewhere, and moves them (see
//! [`correspond`]).
//!
//! The `workspace` rule only picks the workspace. Inside it, dwindle splits
//! whichever tile is under the pointer, so a workspace comes back with the
//! right windows in the wrong places. Once the windows have mapped, restore
//! rebuilds the tiling of each workspace it launched into (see
//! [`crate::tiling`] and [`arrange`]).
//!
//! Windows recorded in one process (a browser's normal and web app windows)
//! are relaunched as one command each, and every command after the first
//! hands its window to the process the first one started. Chromium cannot
//! take that hand-off until it has finished starting: a second command that
//! arrives earlier may conclude the profile is unlocked, lose the race for
//! the lock and quit without a window (see [`handoff_leader`]). So such a
//! launch first waits for a window of the process launched before it, and
//! is launched once more if its own window does not appear. Its temporary
//! rule covers only that launch and its relaunch, so that windows the
//! browser reopens by itself are not swept along for longer than needed,
//! and each rule is off before the next handed-off launch installs its own.

use crate::browser::BrowserWindow;
use crate::hypr::{self, Client};
use crate::model::{Layout, MonitorInfo, WindowEntry};
use crate::tiling::{self, Rect};
use anyhow::Result;
use std::collections::HashSet;
use std::fs;
use std::path::PathBuf;
use std::thread;
use std::time::{Duration, Instant};

#[derive(Debug, Clone)]
pub struct Options {
    /// Print what would run without running it.
    pub dry_run: bool,
    /// Pause between launches so apps don't all start at once.
    pub stagger: Duration,
    /// Launch only the windows that have no live counterpart. The default:
    /// restoring into a session that still has some of the windows must not
    /// open them twice. Off with `--all`.
    pub missing_only: bool,
    /// After launching, watch this long for windows that missed their exec
    /// rules and move them to their saved workspace. Zero disables it, and
    /// with it `arrange`, which needs to know which window is which.
    pub fixup: Duration,
    /// Afterwards, rebuild the tiling of the dwindle workspaces that got
    /// windows so that tiled windows get their saved position and size.
    pub arrange: bool,
    /// Also rebuild the workspace being looked at (the focused monitor's
    /// active one). Login restore needs it for the workspace it starts on.
    pub arrange_on_screen: bool,
    /// Execute optional `on_enter` / `on_leave` layout hook commands.
    pub run_hooks: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            dry_run: false,
            stagger: Duration::from_millis(250),
            missing_only: true,
            fixup: Duration::from_secs(20),
            arrange: true,
            arrange_on_screen: true,
            run_hooks: true,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct Report {
    pub launched: Vec<String>,
    /// Windows closed gracefully during a context switch (`encore switch`).
    pub closed: Vec<String>,
    pub skipped: Vec<(String, String)>,
    /// Entries that could not be launched, or were launched but could not be
    /// moved to their workspace afterwards, with the reason.
    pub failed: Vec<(String, String)>,
    /// Windows that missed their exec rules (or were repositioned during a
    /// switch / monitor-profile reflow) and were moved afterwards, with the
    /// workspace they were moved to.
    pub moved: Vec<(String, String)>,
    /// Workspaces whose tiling or groups were rebuilt (or already matched),
    /// with what was done.
    pub arranged: Vec<(String, String)>,
    /// Workspaces, or windows in them, whose saved tiled geometry could not
    /// be restored, with the reason.
    pub not_arranged: Vec<(String, String)>,
    /// Things that did not go as planned but were worked around, such as a
    /// window launched a second time because the first launch showed none.
    pub notes: Vec<(String, String)>,
    /// Browser profiles marked as cleanly exited before their browser was
    /// relaunched (or that would be, in a dry run): the `Preferences` file
    /// and the `exit_type` it had.
    pub profiles_marked: Vec<(String, String)>,
}

/// Progress events emitted by [`restore_with_progress`] and
/// [`switch_with_progress`] so callers (like `encore-ui`) can show live
/// progress instead of blocking silently.
#[derive(Debug, Clone)]
pub enum RestoreEvent {
    Closing { count: usize },
    Launching { index: usize, total: usize, label: String },
    WaitingHandoff { label: String },
    Fixup { pending: usize },
    Arranging { workspaces: usize },
    Grouping { groups: usize },
}

/// How often the placement fallback polls the client list if the event socket
/// is unavailable.
const FIXUP_POLL: Duration = Duration::from_millis(300);
/// Pause before rebuilding the tiling, for windows that just mapped.
const ARRANGE_SETTLE: Duration = Duration::from_millis(500);
/// Tries per workspace when the pointer moves between planning and running.
const ARRANGE_ATTEMPTS: usize = 3;
/// Pixels a tiled window may be off its saved geometry and still count as
/// in place (rounding of fractional tiles).
const TILE_TOLERANCE: f64 = 3.0;
/// How long a launch that hands its window to a process started earlier in
/// the same restore waits for that process to show a window. A browser
/// restoring its session on a machine that just booted can take a while.
const HANDOFF_READY_TIMEOUT: Duration = Duration::from_secs(30);
/// How long a handed-off launch waits for its own window before it is
/// launched once more.
const HANDOFF_WINDOW_TIMEOUT: Duration = Duration::from_secs(10);
/// How often those waits poll the client list.
const HANDOFF_POLL: Duration = Duration::from_millis(200);
/// After the first window of an app shows, how long to give the app to
/// reopen its other windows by itself before asking it for them.
const SELF_REOPEN_SETTLE: Duration = Duration::from_secs(2);

/// Special workspaces get ids in -99..=-2 (`SPECIAL_WORKSPACE_START` is -99
/// in Hyprland 0.56); named workspaces are allocated downwards from -1337.
/// Hyprland 0.57 may omit the id; serde then supplies zero. In that case
/// the name distinguishes special workspaces from ordinary named ones.
fn special_id_or_name(id: i32, name: &str) -> bool {
    (-99..=-2).contains(&id) || (id == 0 && crate::capture::is_special_workspace(name))
}

fn is_special(w: &WindowEntry) -> bool {
    special_id_or_name(w.workspace_id, w.workspace_name.trim())
}

/// Workspace selector for a saved window: the id for normal workspaces,
/// `special:<name>` for special ones and `name:<name>` for named ones. The
/// same string works in the `workspace` exec rule and in `hl.dsp.window.move`.
pub fn workspace_selector(w: &WindowEntry) -> Result<String, String> {
    workspace_selector_for(w.workspace_id, w.workspace_name.trim())
}

fn workspace_selector_for(id: i32, name: &str) -> Result<String, String> {
    if id > 0 {
        return Ok(id.to_string());
    }
    let sel = if special_id_or_name(id, name) {
        if name.is_empty() || name == "special" {
            "special".to_string()
        } else if name.starts_with("special:") {
            name.to_string()
        } else {
            format!("special:{name}")
        }
    } else if name.is_empty() {
        return Err(format!("named workspace {id} has no name recorded"));
    } else {
        format!("name:{name}")
    };

    Ok(sel)
}

/// Inline rules are `;`-separated inside `[...]` and Hyprland cuts the list
/// at the first `]`, so values containing either cannot be expressed.
fn rule_value(what: &str, v: &str) -> Result<(), String> {
    if v.contains(';') || v.contains(']') {
        Err(format!(
            "{what} `{v}` contains `;` or `]`, which exec rules cannot carry"
        ))
    } else {
        Ok(())
    }
}

/// One placement rule for a relaunched window. Both the inline `exec` rules
/// and the temporary named rule of a handed-off launch are rendered from
/// these, so the two cannot drift apart.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Effect {
    /// Workspace selector (see [`workspace_selector`]); always silent.
    Workspace(String),
    /// Monitor name; always silent.
    Monitor(String),
    Float,
    Size(i32, i32),
    /// Monitor-local position.
    Move(i32, i32),
    Center,
    Pin,
    Maximize,
    Fullscreen,
}

impl Effect {
    /// The rule as written inside `exec [...]`.
    fn exec_rule(&self) -> String {
        match self {
            Effect::Workspace(ws) => format!("workspace {ws} silent"),
            // Without `silent` the rule focuses that monitor when it differs
            // from the current one.
            Effect::Monitor(m) => format!("monitor {m} silent"),
            Effect::Float => "float".into(),
            Effect::Size(w, h) => format!("size {w} {h}"),
            Effect::Move(x, y) => format!("move {x} {y}"),
            Effect::Center => "center".into(),
            Effect::Pin => "pin".into(),
            Effect::Maximize => "maximize".into(),
            Effect::Fullscreen => "fullscreen".into(),
        }
    }

    /// The field of an `hl.window_rule` spec that has the same effect, for
    /// those verified live on Hyprland 0.56.2 to place a window that maps
    /// without changing focus or the workspace on screen. `None` for the
    /// rest (see [`handoff_rule_fields`]).
    fn rule_field(&self) -> Option<(&'static str, hypr::RuleValue)> {
        use hypr::RuleValue::{On, Str};
        Some(match self {
            Effect::Workspace(ws) => ("workspace", Str(format!("{ws} silent"))),
            Effect::Float => ("float", On),
            Effect::Size(w, h) => ("size", Str(format!("{w} {h}"))),
            Effect::Move(x, y) => ("move", Str(format!("{x} {y}"))),
            Effect::Center => ("center", On),
            Effect::Maximize => ("maximize", On),
            Effect::Fullscreen => ("fullscreen", On),
            Effect::Monitor(_) | Effect::Pin => return None,
        })
    }
}

/// The placement rules of a saved window.
///
/// `saved` are the monitors recorded in the layout (to turn the global `at`
/// into monitor-local coordinates, which is what the `move` rule takes) and
/// `connected` the names of the monitors present now; `None` means unknown,
/// in which case the saved monitor is assumed present.
pub fn effects_for(
    w: &WindowEntry,
    saved: &[MonitorInfo],
    connected: Option<&[String]>,
) -> Result<Vec<Effect>, String> {
    let ws = workspace_selector(w)?;
    rule_value("workspace", &ws)?;
    let mut rules = vec![Effect::Workspace(ws)];

    let present = !w.monitor.is_empty() && connected.is_none_or(|c| c.contains(&w.monitor));
    if present {
        rule_value("monitor", &w.monitor)?;
        rules.push(Effect::Monitor(w.monitor.clone()));
    }
    if w.floating {
        rules.push(Effect::Float);
        rules.push(Effect::Size(w.size[0], w.size[1]));
        // The move rule is relative to the monitor of the target workspace.
        // If the saved monitor is gone, the saved offset means nothing on
        // whichever monitor the workspace lands on, so center instead.
        match saved.iter().find(|m| m.name == w.monitor) {
            Some(m) if present => rules.push(Effect::Move(w.at[0] - m.x, w.at[1] - m.y)),
            _ => rules.push(Effect::Center),
        }
    }
    if w.pinned {
        rules.push(Effect::Pin);
    }
    // `fullscreen` in `hyprctl -j clients` is the internal mode: 0 none,
    // 1 maximized, 2 fullscreen (Hyprland 0.56 `eFullscreenMode`). Older
    // releases used a bitmask where 3 meant both; treat it as fullscreen.
    match w.fullscreen {
        1 => rules.push(Effect::Maximize),
        2 | 3 => rules.push(Effect::Fullscreen),
        _ => {}
    }
    Ok(rules)
}

/// The inline rule list for `exec`, e.g. `workspace 3 silent; float`.
pub fn exec_rules(effects: &[Effect]) -> String {
    effects
        .iter()
        .map(Effect::exec_rule)
        .collect::<Vec<_>>()
        .join("; ")
}

/// Build the inline rule list for `exec` (see [`effects_for`]).
pub fn rules_for(
    w: &WindowEntry,
    saved: &[MonitorInfo],
    connected: Option<&[String]>,
) -> Result<String, String> {
    effects_for(w, saved, connected).map(|e| exec_rules(&e))
}

// ---- temporary rule for a handed-off launch ---------------------------------

/// Window property the temporary rule matches on. Rules are applied when a
/// window maps, and `initial_class` is the class at that moment and never
/// changes afterwards (both keys were verified to match at map time).
const HANDOFF_RULE_MATCH: &str = "initial_class";
/// How many restores can hold a temporary rule at the same time. Each holds
/// at most one at a time, under a name that starts with its slot number.
const HANDOFF_RULE_SLOTS: usize = 8;
/// After this long Hyprland turns a temporary rule off by itself, for when
/// encore is killed before it does: longer than a launch and its relaunch
/// wait for their window.
const HANDOFF_RULE_EXPIRY: Duration =
    Duration::from_secs(2 * HANDOFF_WINDOW_TIMEOUT.as_secs() + 10);

/// The fields of the temporary rule for a window with `effects`, and the
/// effects left to the existing paths. `monitor` is left out: with one
/// monitor here it could not be checked that it neither moves focus nor
/// misplaces a workspace, and the after-the-fact move never set a monitor
/// either. `pin` is left out because a pinned window shows on every
/// workspace, so trying it would have put a window on the user's screen; a
/// handed-off window was never pinned before either.
pub fn handoff_rule_fields(
    effects: &[Effect],
) -> (Vec<(&'static str, hypr::RuleValue)>, Vec<&'static str>) {
    let mut fields = Vec::new();
    let mut left_out = Vec::new();
    for e in effects {
        match e.rule_field() {
            Some(f) => fields.push(f),
            None => left_out.push(match e {
                Effect::Monitor(_) => "monitor",
                _ => "pin",
            }),
        }
    }
    (fields, left_out)
}

/// The rule's name: `encore-handoff-<slot>-<fields>`, e.g.
/// `encore-handoff-0-workspace-float-size-move`. Redeclaring a rule merges
/// into its earlier declaration, so a name is only ever used with one set
/// of fields; that makes the names at most slots × field sets (9: tiled or
/// floating with `move` or `center`, each plain, maximized or fullscreen).
pub fn handoff_rule_name(slot: usize, fields: &[(&str, hypr::RuleValue)]) -> String {
    let keys: Vec<&str> = fields.iter().map(|(k, _)| *k).collect();
    format!("encore-handoff-{slot}-{}", keys.join("-"))
}

/// The pattern for the class a handed-off window will map with: its saved
/// initial class (or class, if none was recorded), matched exactly.
pub fn handoff_rule_pattern(w: &WindowEntry) -> Option<String> {
    let class = if w.initial_class.is_empty() {
        &w.class
    } else {
        &w.initial_class
    };
    (!class.is_empty()).then(|| format!("^{}$", hypr::regex_quote(class)))
}

/// A slot for a temporary rule: an exclusive `flock` on
/// `$XDG_RUNTIME_DIR/encore/handoff-rule-<n>.lock`. It is per user rather
/// than per state dir, so restores with different `XDG_STATE_HOME` still
/// get different names; the lock dies with the process.
fn take_rule_slot() -> anyhow::Result<(usize, fs::File)> {
    let runtime = std::env::var_os("XDG_RUNTIME_DIR")
        .ok_or_else(|| anyhow::anyhow!("XDG_RUNTIME_DIR is not set"))?;
    let dir = std::path::PathBuf::from(runtime).join("encore");
    for n in 0..HANDOFF_RULE_SLOTS {
        let file = crate::guard::open_lock(&dir, &format!("handoff-rule-{n}.lock"))?;
        match file.try_lock() {
            Ok(()) => return Ok((n, file)),
            Err(fs::TryLockError::WouldBlock) => continue,
            Err(fs::TryLockError::Error(e)) => return Err(e.into()),
        }
    }
    anyhow::bail!("all {HANDOFF_RULE_SLOTS} rule slots are taken by other restores")
}

/// A temporary named window rule that places the window of a handed-off
/// launch. Turned off when dropped, so that it never outlives the launch's
/// wait whichever way the loop leaves it; Hyprland turns it off by itself
/// after [`HANDOFF_RULE_EXPIRY`] should encore die first.
struct HandoffRule {
    name: String,
    active: bool,
    /// Held for as long as the rule is on; released after it is turned off
    /// (fields drop after `Drop::drop`).
    _slot: fs::File,
}

impl HandoffRule {
    fn install(w: &WindowEntry, effects: &[Effect]) -> anyhow::Result<Self> {
        let pattern =
            handoff_rule_pattern(w).ok_or_else(|| anyhow::anyhow!("no class recorded"))?;
        let (fields, _) = handoff_rule_fields(effects);
        let (slot, lock) = take_rule_slot()?;
        let name = handoff_rule_name(slot, &fields);
        hypr::install_temp_rule(
            &name,
            HANDOFF_RULE_MATCH,
            &pattern,
            &fields,
            HANDOFF_RULE_EXPIRY,
        )?;
        Ok(HandoffRule {
            name,
            active: true,
            _slot: lock,
        })
    }

    fn disable(mut self) -> anyhow::Result<()> {
        self.active = false;
        hypr::disable_rule(&self.name)
    }
}

impl Drop for HandoffRule {
    fn drop(&mut self) {
        if self.active {
            let _ = hypr::disable_rule(&self.name);
        }
    }
}

/// What `--dry-run` shows for the temporary rule of a handed-off launch.
fn handoff_rule_preview(w: &WindowEntry, effects: &[Effect]) -> String {
    let Some(pattern) = handoff_rule_pattern(w) else {
        return "no temporary window rule (no class recorded)".into();
    };
    let (fields, left_out) = handoff_rule_fields(effects);
    let mut s = format!(
        "until its window appears (at most {} s): {}",
        HANDOFF_RULE_EXPIRY.as_secs(),
        hypr::window_rule_lua(
            &handoff_rule_name(0, &fields),
            HANDOFF_RULE_MATCH,
            &pattern,
            &fields
        )
    );
    if !left_out.is_empty() {
        s.push_str(&format!(" (not carried: {})", left_out.join(", ")));
    }
    s
}

fn label(w: &WindowEntry) -> String {
    if w.title.is_empty() {
        w.class.clone()
    } else {
        format!("{} ({})", w.class, w.title)
    }
}

fn same_class(class: &str, initial_class: &str, c: &Client) -> bool {
    (!class.is_empty() && c.class == class)
        || (!initial_class.is_empty() && c.initial_class == initial_class)
}

// Only positive IDs are stable. Zero means omitted, and named/special
// workspaces can receive new negative IDs. An empty name is not an identity.
fn workspace_matches(id: i32, name: &str, other_id: i32, other_name: &str) -> bool {
    if id > 0 && other_id > 0 {
        id == other_id
    } else {
        !name.is_empty() && name == other_name
    }
}

fn on_workspace(id: i32, name: &str, c: &Client) -> bool {
    workspace_matches(id, name, c.workspace.id, &c.workspace.name)
}

/// For `--missing`: decide which saved windows already have a live
/// counterpart. Returns, per entry, the index into `live` it was paired with.
///
/// Windows are compared by class as a multiset: with N saved and M live
/// windows of a class, min(N, M) saved entries count as present and the rest
/// are launched. Titles and workspaces only decide *which* saved entries get
/// paired, so that a title that changed (terminals, browsers) never causes a
/// duplicate. Pairing runs in passes from the strictest key to the loosest:
/// class+title+workspace, class+title, class+workspace, class.
pub fn match_present(entries: &[&WindowEntry], live: &[Client]) -> Vec<Option<usize>> {
    let live: Vec<(usize, &Client)> = live.iter().enumerate().filter(|(_, c)| c.mapped).collect();
    let mut taken = vec![false; live.len()];
    let mut out = vec![None; entries.len()];
    let passes: [(bool, bool); 4] = [(true, true), (true, false), (false, true), (false, false)];
    for (by_title, by_ws) in passes {
        for (i, w) in entries.iter().enumerate() {
            if out[i].is_some() {
                continue;
            }
            let found = live.iter().enumerate().find(|(j, (_, c))| {
                !taken[*j]
                    && same_class(&w.class, &w.initial_class, c)
                    && (!by_title || (!w.title.is_empty() && c.title == w.title))
                    && (!by_ws || on_workspace(w.workspace_id, &w.workspace_name, c))
            });
            if let Some((j, (idx, _))) = found {
                taken[j] = true;
                out[i] = Some(*idx);
            }
        }
    }
    out
}

/// A launched layout entry whose window has not been seen yet.
#[derive(Debug, Clone)]
pub struct Pending {
    /// Index of the entry in the layout.
    pub entry: usize,
    pub label: String,
    pub class: String,
    pub initial_class: String,
    pub title: String,
    pub workspace_id: i32,
    pub workspace_name: String,
    /// Where to move a stray window, as for [`workspace_selector`].
    pub selector: String,
    /// Optional 0-based creation order among windows of the same recorded
    /// process and class, used to disambiguate duplicate titles on restore.
    pub window_order: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Placement {
    /// The window mapped where it belongs; nothing to do.
    InPlace { pending: usize, address: String },
    /// The window mapped elsewhere; move it to `workspace`.
    Move {
        pending: usize,
        address: String,
        workspace: String,
    },
}

/// Whether a browser window title looks like a transient loading placeholder
/// (before session-restored tabs finish loading their actual titles).
pub fn is_transient_title(title: &str) -> bool {
    let t = title.trim();
    t.is_empty()
        || t.eq_ignore_ascii_case("New Tab")
        || t.starts_with("New Tab -")
        || t.starts_with("New Tab —")
        || t.eq_ignore_ascii_case("Untitled")
        || t.starts_with("Untitled -")
        || t.starts_with("Untitled —")
        || matches!(
            t,
            "Google Chrome"
                | "Chromium"
                | "Brave"
                | "Vivaldi"
                | "Microsoft Edge"
                | "Opera"
                | "Helium"
                | "Mozilla Firefox"
                | "Firefox"
                | "Zen Browser"
                | "LibreWolf"
                | "Floorp"
                | "Waterfox"
                | "Loading..."
                | "Loading…"
        )
}

/// Normalize a window title for fuzzy matching by stripping volatile unread
/// counts and activity markers (e.g. `"(3) Slack"`, `"• (12) Discord"`,
/// `"Inbox (1) - Mail - Google Chrome"` → `"Inbox - Mail - Google Chrome"`),
/// as well as leading Unicode directional marks.
pub fn normalize_title(title: &str) -> String {
    let mut s = title
        .trim()
        .trim_start_matches(['\u{200e}', '\u{200f}'])
        .trim_start();

    // Strip repeated leading activity/unread prefixes: "• ", "· ", "* ", "(12) ", "[4] ".
    loop {
        if let Some(rest) = s
            .strip_prefix("• ")
            .or_else(|| s.strip_prefix("· "))
            .or_else(|| s.strip_prefix("* "))
        {
            s = rest.trim_start();
            continue;
        }
        if let Some(rest) = strip_leading_bracketed_count(s, '(', ')')
            .or_else(|| strip_leading_bracketed_count(s, '[', ']'))
        {
            s = rest.trim_start();
            continue;
        }
        break;
    }

    // Strip inline unread counts like " (1)" or " (99+)" before common title
    // separators or at the end of the title.
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(pos) = rest.find(" (") {
        let after_open = &rest[pos + 2..];
        if let Some(close) = after_open.find(')') {
            let inner = &after_open[..close];
            let after_close = &after_open[close + 1..];
            let is_count = is_unread_count(inner);
            let at_boundary = after_close.is_empty()
                || after_close.starts_with(" - ")
                || after_close.starts_with(" – ")
                || after_close.starts_with(" — ")
                || after_close.starts_with(" | ")
                || after_close.starts_with(" · ");
            if is_count && at_boundary {
                out.push_str(&rest[..pos]);
                rest = after_close;
                continue;
            }
        }
        out.push_str(&rest[..pos + 2]);
        rest = after_open;
    }
    out.push_str(rest);
    out.trim().to_string()
}

fn is_unread_count(s: &str) -> bool {
    let digits = s.strip_suffix('+').unwrap_or(s);
    !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())
}

fn strip_leading_bracketed_count(s: &str, open: char, close: char) -> Option<&str> {
    let rest = s.strip_prefix(open)?;
    let end = rest.find(close)?;
    if !is_unread_count(&rest[..end]) {
        return None;
    }
    let after = &rest[end + close.len_utf8()..];
    if after.is_empty() || after.starts_with(char::is_whitespace) {
        Some(after)
    } else {
        None
    }
}

/// Stateful multi-tier matcher used by [`correspond_with_options`].
struct CorrespondMatcher<'a> {
    pending: &'a [Pending],
    fresh: Vec<&'a Client>,
    norm_pending: Vec<String>,
    norm_fresh: Vec<String>,
    defer_ambiguous_fallback: bool,
    used: Vec<bool>,
    handled: Vec<bool>,
    dup_deferred_p: Vec<bool>,
    dup_deferred_f: Vec<bool>,
    out: Vec<Placement>,
}

impl<'a> CorrespondMatcher<'a> {
    fn new(
        pending: &'a [Pending],
        before: &[Client],
        now: &'a [Client],
        defer_ambiguous_fallback: bool,
    ) -> Self {
        let old: HashSet<&str> = before.iter().map(|c| c.address.as_str()).collect();
        let mut fresh_indexed: Vec<(usize, &Client)> = now
            .iter()
            .filter(|c| c.mapped && !c.class.is_empty() && !old.contains(c.address.as_str()))
            .enumerate()
            .collect();
        // Sort by Hyprland `stableId` ascending when present so fresh windows
        // are in deterministic creation order; preserves `now` order otherwise.
        fresh_indexed.sort_by_key(|&(orig_idx, c)| {
            let sid = hypr::parse_stable_id(&c.stable_id);
            (sid.is_none(), sid, orig_idx)
        });
        let fresh: Vec<&Client> = fresh_indexed.into_iter().map(|(_, c)| c).collect();
        let norm_pending = pending.iter().map(|p| normalize_title(&p.title)).collect();
        let norm_fresh = fresh.iter().map(|c| normalize_title(&c.title)).collect();
        let p_len = pending.len();
        let f_len = fresh.len();
        Self {
            pending,
            fresh,
            norm_pending,
            norm_fresh,
            defer_ambiguous_fallback,
            used: vec![false; p_len],
            handled: vec![false; f_len],
            dup_deferred_p: vec![false; p_len],
            dup_deferred_f: vec![false; f_len],
            out: Vec::new(),
        }
    }

    fn emit(&mut self, pending_idx: usize, fresh_idx: usize) {
        self.used[pending_idx] = true;
        self.handled[fresh_idx] = true;
        let c = self.fresh[fresh_idx];
        let p = &self.pending[pending_idx];
        if on_workspace(p.workspace_id, &p.workspace_name, c) {
            self.out.push(Placement::InPlace {
                pending: pending_idx,
                address: c.address.clone(),
            });
        } else {
            self.out.push(Placement::Move {
                pending: pending_idx,
                address: c.address.clone(),
                workspace: p.selector.clone(),
            });
        }
    }

    fn pending_key(&self, i: usize, exact_title: bool) -> &str {
        if exact_title {
            self.pending[i].title.as_str()
        } else {
            self.norm_pending[i].as_str()
        }
    }

    fn fresh_key(&self, k: usize, exact_title: bool) -> &str {
        if exact_title {
            self.fresh[k].title.as_str()
        } else {
            self.norm_fresh[k].as_str()
        }
    }

    /// Tier 1 (`exact_title = true`) or Tier 2 (`exact_title = false`,
    /// normalized title): pair duplicate-title groups that carry recorded
    /// creation order (`window_order`) in ascending `(window_order, stableId)`
    /// order before single-window matching so two windows sharing an identical
    /// active tab title (e.g. two Gmail windows with different background tabs)
    /// do not swap workspaces.
    fn match_title_tier(&mut self, exact_title: bool) {
        let mut dup_visited = vec![false; self.pending.len()];
        let mut tier_deferred_p = vec![false; self.pending.len()];
        let mut tier_deferred_f = vec![false; self.fresh.len()];

        for i in 0..self.pending.len() {
            if self.used[i]
                || dup_visited[i]
                || self.pending[i].class.is_empty()
                || self.pending_key(i, exact_title).is_empty()
            {
                continue;
            }
            let key = self.pending_key(i, exact_title).to_string();
            let class = &self.pending[i].class;
            let mut p_group: Vec<usize> = (i..self.pending.len())
                .filter(|&j| {
                    !self.used[j]
                        && !dup_visited[j]
                        && self.pending[j].class == *class
                        && self.pending_key(j, exact_title) == key
                })
                .collect();
            for &j in &p_group {
                dup_visited[j] = true;
            }
            if p_group.len() < 2
                || !p_group
                    .iter()
                    .all(|&j| self.pending[j].window_order.is_some())
            {
                continue;
            }
            let f_group: Vec<usize> = (0..self.fresh.len())
                .filter(|&k| {
                    !self.handled[k]
                        && same_class(
                            &self.pending[i].class,
                            &self.pending[i].initial_class,
                            self.fresh[k],
                        )
                        && self.fresh_key(k, exact_title) == key
                })
                .collect();
            if f_group.is_empty() {
                if self.defer_ambiguous_fallback {
                    for &j in &p_group {
                        tier_deferred_p[j] = true;
                    }
                }
                continue;
            }
            if !f_group
                .iter()
                .all(|&k| hypr::parse_stable_id(&self.fresh[k].stable_id).is_some())
            {
                continue;
            }
            p_group.sort_by_key(|&j| (self.pending[j].window_order, j));
            if f_group.len() >= p_group.len() {
                for (&pi, &fk) in p_group.iter().zip(f_group.iter()) {
                    self.emit(pi, fk);
                }
            } else if exact_title || self.defer_ambiguous_fallback {
                // In Tier 1, always defer partial duplicate matches so Tier 2
                // can see the full normalized group (e.g. "Inbox (1)" + "Inbox (2)").
                // In Tier 2 while settling, wait for remaining duplicates to load.
                for &j in &p_group {
                    tier_deferred_p[j] = true;
                }
                for &k in &f_group {
                    tier_deferred_f[k] = true;
                }
            } else {
                // Tier 2 post-settle: if enough same-class ordered fresh
                // windows exist overall, leave the group to Tier 3's ordered
                // fallback instead of greedily zipping a partial subset.
                let ordered_class_fresh = (0..self.fresh.len())
                    .filter(|&k| {
                        !self.handled[k]
                            && same_class(
                                &self.pending[i].class,
                                &self.pending[i].initial_class,
                                self.fresh[k],
                            )
                            && hypr::parse_stable_id(&self.fresh[k].stable_id).is_some()
                    })
                    .count();
                if ordered_class_fresh >= p_group.len() {
                    for &j in &p_group {
                        tier_deferred_p[j] = true;
                    }
                    for &k in &f_group {
                        tier_deferred_f[k] = true;
                    }
                } else {
                    for (&pi, &fk) in p_group.iter().zip(f_group.iter()) {
                        self.emit(pi, fk);
                    }
                }
            }
        }

        // Standard exact/normalized matching (in-place first, then stray) for
        // unique-title entries and unordered duplicates.
        for in_place in [true, false] {
            for k in 0..self.fresh.len() {
                if self.handled[k]
                    || tier_deferred_f[k]
                    || self.fresh_key(k, exact_title).is_empty()
                {
                    continue;
                }
                let c = self.fresh[k];
                let key = self.fresh_key(k, exact_title);
                let found = (0..self.pending.len()).find(|&i| {
                    !self.used[i]
                        && !tier_deferred_p[i]
                        && same_class(&self.pending[i].class, &self.pending[i].initial_class, c)
                        && (!in_place
                            || on_workspace(
                                self.pending[i].workspace_id,
                                &self.pending[i].workspace_name,
                                c,
                            ))
                        && self.pending_key(i, exact_title) == key
                });
                if let Some(i) = found {
                    self.emit(i, k);
                }
            }
        }

        if !exact_title && self.defer_ambiguous_fallback {
            self.dup_deferred_p = tier_deferred_p;
            self.dup_deferred_f = tier_deferred_f;
        }
    }

    /// Tier 3 (post-settle): when titles no longer match at all, pair remaining
    /// same-class ordered entries by `(window_order, stableId)` before
    /// unordered class-only fallback.
    fn match_ordered_class_fallback(&mut self) {
        if self.defer_ambiguous_fallback {
            return;
        }
        let mut cls_visited = vec![false; self.pending.len()];
        for i in 0..self.pending.len() {
            if self.used[i] || cls_visited[i] || self.pending[i].class.is_empty() {
                continue;
            }
            let class = &self.pending[i].class;
            let mut p_group: Vec<usize> = (i..self.pending.len())
                .filter(|&j| !self.used[j] && !cls_visited[j] && self.pending[j].class == *class)
                .collect();
            for &j in &p_group {
                cls_visited[j] = true;
            }
            if p_group.len() < 2
                || !p_group
                    .iter()
                    .all(|&j| self.pending[j].window_order.is_some())
            {
                continue;
            }
            let f_group: Vec<usize> = (0..self.fresh.len())
                .filter(|&k| {
                    !self.handled[k]
                        && same_class(
                            &self.pending[i].class,
                            &self.pending[i].initial_class,
                            self.fresh[k],
                        )
                })
                .collect();
            if f_group.len() >= 2
                && f_group
                    .iter()
                    .all(|&k| hypr::parse_stable_id(&self.fresh[k].stable_id).is_some())
            {
                p_group.sort_by_key(|&j| (self.pending[j].window_order, j));
                for (&pi, &fk) in p_group.iter().zip(f_group.iter()) {
                    self.emit(pi, fk);
                }
            }
        }
    }

    /// Tier 4: unordered class-only fallback (in-place first, then stray).
    fn match_class_fallback(&mut self) {
        for in_place in [true, false] {
            for k in 0..self.fresh.len() {
                if self.handled[k] || self.dup_deferred_f[k] {
                    continue;
                }
                let c = self.fresh[k];
                if self.defer_ambiguous_fallback {
                    let mut distinct_titles: HashSet<&str> = HashSet::new();
                    let mut ordered_titled = 0usize;
                    for (i, p) in self.pending.iter().enumerate() {
                        if !self.used[i]
                            && same_class(&p.class, &p.initial_class, c)
                            && !p.title.is_empty()
                        {
                            distinct_titles.insert(p.title.as_str());
                            if p.window_order.is_some() {
                                ordered_titled += 1;
                            }
                        }
                    }
                    let has_stable_id = hypr::parse_stable_id(&c.stable_id).is_some();
                    // Defer stray windows whenever 2+ ambiguous entries remain.
                    // For in-place windows, defer while the title is transient
                    // or when 2+ creation-ordered entries remain (so Tier 3 can
                    // pair them in creation order after settle instead of
                    // swapping on WS 1), while still letting settled terminals
                    // (`window_order == None`) resolve immediately.
                    let should_defer = if !in_place {
                        distinct_titles.len() >= 2 || ordered_titled >= 2
                    } else {
                        (is_transient_title(&c.title)
                            && (distinct_titles.len() >= 2 || ordered_titled >= 2))
                            || (ordered_titled >= 2 && has_stable_id)
                    };
                    if should_defer {
                        continue;
                    }
                }
                let found = (0..self.pending.len()).find(|&i| {
                    !self.used[i]
                        && !self.dup_deferred_p[i]
                        && same_class(&self.pending[i].class, &self.pending[i].initial_class, c)
                        && (!in_place
                            || on_workspace(
                                self.pending[i].workspace_id,
                                &self.pending[i].workspace_name,
                                c,
                            ))
                });
                if let Some(i) = found {
                    self.emit(i, k);
                }
            }
        }
    }
}

/// Pair windows that appeared since `before` with pending entries.
pub fn correspond(pending: &[Pending], before: &[Client], now: &[Client]) -> Vec<Placement> {
    correspond_with_options(pending, before, now, false)
}

/// Like [`correspond`], optionally deferring ambiguous fallback passes (such as
/// 2+ reopened Chrome windows with distinct or duplicate saved titles) while
/// windows are still loading their titles during startup.
pub fn correspond_with_options(
    pending: &[Pending],
    before: &[Client],
    now: &[Client],
    defer_ambiguous_fallback: bool,
) -> Vec<Placement> {
    let mut matcher = CorrespondMatcher::new(pending, before, now, defer_ambiguous_fallback);
    matcher.match_title_tier(true);
    matcher.match_title_tier(false);
    matcher.match_ordered_class_fallback();
    matcher.match_class_fallback();
    matcher.out
}

/// For the `k`-th launch of `order`, the earlier entry (an index into
/// `order`) it hands its window to: the first one launched from the same
/// recorded process. `launched[j]` says whether entry `j` was launched.
///
/// The process launched for that entry has to be up before this launch can
/// hand off to it. Chromium in particular cannot take a hand-off while it is
/// still starting: the second process finds no socket to connect to, and
/// when its executable is not named `chrome` (Arch's is `chromium`) it takes
/// the first process's profile lock for a stale one, removes it, and then
/// either loses the race to create its own and quits ("Failed to create a
/// ProcessSingleton for your profile directory", no window) or runs as a
/// second browser on the same profile.
pub fn handoff_leader(order: &[&WindowEntry], launched: &[bool], k: usize) -> Option<usize> {
    let pid = order[k].pid;
    if pid <= 0 {
        return None;
    }
    (0..k).find(|&j| launched[j] && order[j].pid == pid)
}

/// Whether a non-secondary leader entry shares its recorded process with at
/// least one active secondary window in `layout`.
///
/// For multi-window session-restoring processes (such as Chromium), the first
/// window to map after launch may belong to a different saved workspace and
/// consume the leader's one-shot `exec` / handoff rule, so the leader must
/// stay in `fix_placement` to be title-matched rather than prematurely bound.
fn leader_has_secondary(layout: &Layout, leader: &WindowEntry) -> bool {
    leader.pid > 0
        && !leader.secondary
        && layout.windows.iter().any(|other| {
            other.secondary
                && !other.disabled
                && other.pid == leader.pid
                && !std::ptr::eq(other, leader)
        })
}

/// Entries whose workspaces should be considered by `arrange`: all launched
/// entries plus any secondary entries resolved by `fix_placement` (so
/// workspaces containing only session-restored secondary windows are arranged
/// too, without touching unrelated already-running `--missing` workspaces).
fn arrange_entries<'a>(
    layout: &'a Layout,
    launched: &[&'a WindowEntry],
    resolved: &[(usize, String)],
) -> Vec<&'a WindowEntry> {
    if launched.is_empty() {
        return layout.windows.iter().filter(|w| !w.disabled).collect();
    }
    let mut entries = launched.to_vec();
    for (idx, _) in resolved {
        if let Some(w) = layout.windows.get(*idx) {
            if !w.disabled && !entries.iter().any(|e| std::ptr::eq(*e, w)) {
                entries.push(w);
            }
        }
    }
    entries
}

/// What the window of a launched entry looks like, to spot it among the
/// windows that appear.
#[derive(Debug, Clone, Copy)]
pub struct Expect<'a> {
    pub class: &'a str,
    pub initial_class: &'a str,
    /// Also accept any window whose process runs this executable (argv[0]
    /// as recorded), whatever its class.
    pub exe: Option<&'a str>,
}

impl<'a> Expect<'a> {
    fn of(w: &'a WindowEntry, any_window_of_exe: bool) -> Self {
        Expect {
            class: &w.class,
            initial_class: &w.initial_class,
            // Not with a command override or through a desktop entry: argv
            // is not what runs then.
            exe: (any_window_of_exe
                && w.launch.command.is_none()
                && !w.launch.desktop.as_ref().is_some_and(|d| d.relaunch))
            .then(|| w.launch.argv.first().map(String::as_str))
            .flatten(),
        }
    }
}

/// Whether the executable `actual` (from `/proc/<pid>/exe`) is `recorded`
/// (argv[0]: a path, or a bare name looked up in `PATH`).
fn same_exe(recorded: &str, actual: &str) -> bool {
    let actual = actual.trim_end_matches(" (deleted)");
    if recorded.contains('/') {
        actual == recorded
    } else {
        crate::terminal::basename(actual) == recorded
    }
}

/// The first mapped window in `now` that is not in `known` and looks like
/// `want`. A class match wins over an executable match. `exe_of` gives the
/// executable of a pid.
pub fn find_new_window(
    want: &Expect,
    known: &HashSet<String>,
    now: &[Client],
    exe_of: &dyn Fn(i32) -> Option<String>,
) -> Option<String> {
    let fresh = || {
        now.iter()
            .filter(|c| c.mapped && !c.class.is_empty() && !known.contains(&c.address))
    };
    fresh()
        .find(|c| same_class(want.class, want.initial_class, c))
        .or_else(|| {
            let exe = want.exe?;
            fresh().find(|c| exe_of(c.pid).is_some_and(|e| same_exe(exe, &e)))
        })
        .map(|c| c.address.clone())
}

/// Whether a process already runs the program this entry was recorded
/// from, given the executables of the live processes. Launching then most
/// likely hands the window to that process (a single-instance app that
/// outlived its windows, such as Nautilus for a few seconds after its last
/// window closes, or a browser with only web app windows open), where the
/// exec rules cannot reach it. Terminals start a process per window and are
/// never handed off; with a command override the recorded program is not
/// what runs.
pub fn program_running<'a>(w: &WindowEntry, exes: impl IntoIterator<Item = &'a str>) -> bool {
    if w.launch.terminal.is_some() || w.launch.command.is_some() {
        return false;
    }
    let Some(recorded) = w.launch.argv.first().filter(|a| !a.is_empty()) else {
        return false;
    };
    exes.into_iter().any(|e| same_exe(recorded, e))
}

/// The executables of the live processes, from `/proc`.
fn live_exes() -> Vec<String> {
    let Ok(entries) = fs::read_dir("/proc") else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|e| e.file_name().to_str()?.parse::<i32>().ok())
        .filter_map(read_exe)
        .collect()
}

fn read_exe(pid: i32) -> Option<String> {
    fs::read_link(format!("/proc/{pid}/exe"))
        .ok()
        .map(|p| p.to_string_lossy().into_owned())
}

/// Event-driven waiter on Hyprland's `.socket2.sock` that wakes immediately
/// when windows open, move, or retitle, falling back to `thread::sleep` when
/// the event socket is unavailable.
struct WindowWaiter {
    events: Option<hypr::Events>,
    poll: Duration,
}

impl WindowWaiter {
    fn new(poll: Duration) -> Self {
        Self {
            events: hypr::Events::connect(poll).ok(),
            poll,
        }
    }

    /// Block until a relevant window event arrives or `max_wait` elapses.
    fn wait_until(&mut self, deadline: Instant) {
        let now = Instant::now();
        if now >= deadline {
            return;
        }
        let step = self.poll.min(deadline - now);
        if let Some(ev) = self.events.as_mut() {
            let _ = ev.set_timeout(step);
            while Instant::now() < deadline {
                match ev.next() {
                    Some(Ok(e)) => {
                        if matches!(
                            e.name.as_str(),
                            "openwindow" | "movewindow" | "movewindowv2" | "windowtitle" | "windowtitlev2" | hypr::TICK
                        ) {
                            return;
                        }
                    }
                    _ => {
                        self.events = None;
                        break;
                    }
                }
            }
        } else {
            thread::sleep(step);
        }
    }
}

/// Wait for up to `timeout` for a new window like `want` using Hyprland's
/// event socket. A window found is added to `known`, so that it is not taken
/// for another entry's.
fn wait_for_window(
    want: &Expect,
    known: &mut HashSet<String>,
    timeout: Duration,
    waiter: &mut WindowWaiter,
) -> Option<String> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Ok(now) = hypr::clients() {
            if let Some(a) = find_new_window(want, known, &now, &read_exe) {
                known.insert(a.clone());
                return Some(a);
            }
        }
        if Instant::now() >= deadline {
            return None;
        }
        waiter.wait_until(deadline);
    }
}

/// Web app windows launch after everything else (the sort is stable, so the
/// layout order is otherwise kept). A browser started by a web app launch
/// does not restore its previous session, and the normal window launched
/// afterwards is handed to that process and opens empty; starting the normal
/// window first avoids that.
///
/// Secondary windows that are launched (a new-window command or a command
/// override; see [`crate::new_window::relaunched`]) launch late too: their
/// command asks the process started for the first window of the same
/// recorded process for another one, so that window has to be launched
/// first, and the layout is sorted by position, not by process.
pub fn launches_late(w: &WindowEntry) -> bool {
    w.secondary
        || matches!(
            w.launch.browser,
            Some(BrowserWindow::WebApp { .. } | BrowserWindow::InstalledApp { .. })
        )
}

/// Why an entry is not launched, or `None` if it is. A secondary window is
/// launched when it has a new-window command or a command override (see
/// [`crate::new_window::relaunched`]); `encore watch` expects back the same
/// windows (see [`crate::watch::launchable`]). The skip cases of
/// [`method`].
pub fn skip_reason(w: &WindowEntry) -> Option<&'static str> {
    method(w).skip_reason()
}

/// How restore brings a window back, from the layout alone (whether the
/// window is already open, which decides whether it is launched at all
/// without `--all`, is up to the live session).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Method {
    /// Not launched: `disabled` is set.
    Disabled,
    /// Not launched: a later normal window of a browser, which the
    /// browser's own session restore brings back.
    BrowserSession,
    /// Not launched: a later window of another app's process, with no
    /// new-window command and no override.
    SharedProcess,
    /// Not launched: nothing recorded to run.
    NoCommand,
    /// The user's `launch.command`, as it is.
    Override,
    /// The app's desktop entry (`launch.desktop` marked `relaunch`).
    DesktopEntry,
    /// The app's new-window command, once its first window is up.
    NewWindow,
    /// The terminal, opened in its shell's directory; `foreground` when
    /// it also reruns the program that was in the foreground.
    Terminal { foreground: bool },
    /// The browser's first normal window; the browser's session restore
    /// reopens its tabs and its other normal windows.
    Browser,
    /// A browser web app window (`--app=` or `--app-id=`).
    WebApp,
    /// The recorded command line, replayed.
    Replay,
}

impl Method {
    /// Why a window with this method is not launched, or `None` if it is.
    pub fn skip_reason(self) -> Option<&'static str> {
        match self {
            Method::Disabled => Some("disabled"),
            Method::BrowserSession | Method::SharedProcess => {
                Some("shares a process with an earlier window")
            }
            Method::NoCommand => Some("no launch command recorded"),
            _ => None,
        }
    }

    pub fn launched(self) -> bool {
        self.skip_reason().is_none()
    }

    /// A few plain words for the UI.
    pub fn describe(self) -> &'static str {
        match self {
            Method::Disabled => "not launched: disabled",
            Method::BrowserSession => "not launched: the browser's session restore reopens it",
            Method::SharedProcess => {
                "not launched: shares a process with an earlier window, and the app has no new-window command"
            }
            Method::NoCommand => "not launched: no launch command recorded",
            Method::Override => "runs your command override",
            Method::DesktopEntry => "relaunched through its desktop entry",
            Method::NewWindow => "asks the app for a new window once its first window is up",
            Method::Terminal { foreground: false } => {
                "terminal, reopened in its shell's directory"
            }
            Method::Terminal { foreground: true } => {
                "terminal, reopened in its shell's directory with its program rerun"
            }
            Method::Browser => "browser; its session restore reopens the tabs",
            Method::WebApp => "web app window",
            Method::Replay => "replays the recorded command line",
        }
    }
}

/// How restore brings `w` back. Restore skips a window by
/// [`Method::skip_reason`]; for the others, the method follows the same
/// order as [`crate::model::Launch::shell_command_with_env`], which builds
/// the command that runs.
pub fn method(w: &WindowEntry) -> Method {
    if w.disabled {
        return Method::Disabled;
    }
    if !crate::new_window::relaunched(w) {
        return match w.launch.browser {
            Some(BrowserWindow::Normal) => Method::BrowserSession,
            _ => Method::SharedProcess,
        };
    }
    if w.shell_command().is_none() {
        return Method::NoCommand;
    }
    let l = &w.launch;
    if l.command.is_some() {
        Method::Override
    } else if l.new_window.is_some() {
        Method::NewWindow
    } else if l
        .desktop
        .as_ref()
        .is_some_and(|d| d.relaunch && d.shell_command().is_some())
    {
        Method::DesktopEntry
    } else if let Some(t) = &l.terminal {
        Method::Terminal {
            foreground: t.relaunch_foreground && t.foreground.is_some(),
        }
    } else {
        match l.browser {
            Some(BrowserWindow::Normal) => Method::Browser,
            Some(_) => Method::WebApp,
            None => Method::Replay,
        }
    }
}

pub fn restore(layout: &Layout, opts: &Options) -> Result<Report> {
    restore_with_progress(layout, opts, |_| {})
}

pub fn restore_with_progress(
    layout: &Layout,
    opts: &Options,
    mut on_progress: impl FnMut(RestoreEvent),
) -> Result<Report> {
    // Keep `encore watch` from autosaving while windows are still mapping.
    let _guard = if opts.dry_run {
        None
    } else {
        Some(crate::guard::RestoreGuard::acquire()?)
    };
    let mut report = Report::default();
    restore_inner(layout, opts, false, &mut on_progress, &mut report)?;
    Ok(report)
}

/// Pure diff of a live session against a target layout for context switching:
/// returns `(close_indices, reposition_pairs)` where `close_indices` are indices
/// into `live` to close gracefully, and `reposition_pairs` are
/// `(entry_index, live_index)` pairs of kept windows that should be moved to
/// their saved workspace/state.
fn floating_geometry_differs(w: &WindowEntry, c: &Client) -> bool {
    if !w.floating || !c.floating {
        return false;
    }
    (c.at[0] - w.at[0]).abs() > 4
        || (c.at[1] - w.at[1]).abs() > 4
        || (c.size[0] - w.size[0]).abs() > 4
        || (c.size[1] - w.size[1]).abs() > 4
}

pub fn plan_switch_actions(
    layout: &Layout,
    live: &[Client],
    cfg: &crate::config::Config,
) -> (Vec<usize>, Vec<(usize, usize)>) {
    let entries: Vec<(usize, &WindowEntry)> = layout
        .windows
        .iter()
        .enumerate()
        .filter(|(_, w)| !w.disabled)
        .collect();
    let entry_refs: Vec<&WindowEntry> = entries.iter().map(|(_, w)| *w).collect();
    let matches = match_present(&entry_refs, live);
    let mut matched_live: HashSet<usize> = HashSet::new();
    let mut reposition: Vec<(usize, usize)> = Vec::new();
    for ((entry_idx, w), m) in entries.into_iter().zip(matches) {
        if let Some(live_idx) = m {
            matched_live.insert(live_idx);
            let c = &live[live_idx];
            let wrong_ws = !same_workspace(w, c.workspace.id, &c.workspace.name);
            let wrong_state =
                c.floating != w.floating || c.pinned != w.pinned || c.fullscreen != w.fullscreen;
            if wrong_ws || wrong_state || floating_geometry_differs(w, c) {
                reposition.push((entry_idx, live_idx));
            }
        }
    }
    let close: Vec<usize> = live
        .iter()
        .enumerate()
        .filter(|(i, c)| {
            c.mapped
                && !c.hidden
                && !matched_live.contains(i)
                && !cfg.is_ignored(&c.class)
                && !cfg.is_title_ignored(&c.title)
        })
        .map(|(i, _)| i)
        .collect();
    (close, reposition)
}

/// Switch the live Hyprland session to `layout`: optionally snapshots the
/// current session to `previous`, gracefully closes live windows that do not
/// belong to `layout`, moves shared kept windows into place, and launches the
/// missing windows of `layout`.
pub fn switch(layout: &Layout, opts: &Options, save_previous: bool) -> Result<Report> {
    switch_with_progress(layout, opts, save_previous, |_| {})
}

/// Human-readable preview of what `encore switch` will close, keep, and launch.
#[derive(Debug, Clone, Default)]
pub struct SwitchPreview {
    pub close: Vec<String>,
    pub keep: Vec<String>,
    pub launch: Vec<String>,
}

/// Compute a non-destructive preview of switching the live session to `layout`.
pub fn preview_switch(
    layout: &Layout,
    live: &[Client],
    cfg: &crate::config::Config,
) -> SwitchPreview {
    let entries: Vec<(usize, &WindowEntry)> = layout
        .windows
        .iter()
        .enumerate()
        .filter(|(_, w)| !w.disabled)
        .collect();
    let entry_refs: Vec<&WindowEntry> = entries.iter().map(|(_, w)| *w).collect();
    let matches = match_present(&entry_refs, live);
    let mut matched_live: HashSet<usize> = HashSet::new();
    let mut keep = Vec::new();
    let mut launch = Vec::new();
    for ((_, w), m) in entries.into_iter().zip(matches) {
        if let Some(live_idx) = m {
            matched_live.insert(live_idx);
            keep.push(label(w));
        } else if !w.secondary {
            launch.push(label(w));
        }
    }
    let close = live
        .iter()
        .enumerate()
        .filter(|(i, c)| {
            c.mapped
                && !c.hidden
                && !matched_live.contains(i)
                && !cfg.is_ignored(&c.class)
                && !cfg.is_title_ignored(&c.title)
        })
        .map(|(_, c)| {
            if c.title.is_empty() {
                c.class.clone()
            } else {
                format!("{} ({})", c.class, c.title)
            }
        })
        .collect();
    SwitchPreview {
        close,
        keep,
        launch,
    }
}

/// Rewrite every window of `layout` onto `target_ws_id` / `target_mon` so a
/// saved single-workspace template can be stamped onto any workspace & display,
/// scaling window coordinates proportionally from the saved monitor's logical
/// bounds into the target monitor's logical bounds.
pub fn remap_to_workspace(
    layout: &Layout,
    target_ws_id: i32,
    target_ws_name: &str,
    target_mon: &hypr::Monitor,
) -> Layout {
    let logical_size = |w: i32, h: i32, scale: f32, transform: i32| -> (f32, f32) {
        let s = if scale > 0.0 { scale } else { 1.0 };
        if transform % 2 == 1 {
            ((h as f32 / s).max(1.0), (w as f32 / s).max(1.0))
        } else {
            ((w as f32 / s).max(1.0), (h as f32 / s).max(1.0))
        }
    };
    let (tw, th) = logical_size(
        target_mon.width,
        target_mon.height,
        target_mon.scale,
        target_mon.transform,
    );
    let mut out = layout.clone();
    for w in &mut out.windows {
        if let Some(src) = layout.monitors.iter().find(|m| m.name == w.monitor) {
            let (sw, sh) = logical_size(src.width, src.height, src.scale, src.transform);
            let rx = (w.at[0] - src.x) as f32 / sw;
            let ry = (w.at[1] - src.y) as f32 / sh;
            let rw = w.size[0] as f32 / sw;
            let rh = w.size[1] as f32 / sh;
            w.at = [
                target_mon.x + (rx * tw).round() as i32,
                target_mon.y + (ry * th).round() as i32,
            ];
            w.size = [
                (rw * tw).round().max(1.0) as i32,
                (rh * th).round().max(1.0) as i32,
            ];
        }
        w.workspace_id = target_ws_id;
        w.workspace_name = target_ws_name.to_string();
        w.monitor = target_mon.name.clone();
    }
    out.monitors = vec![MonitorInfo {
        id: target_mon.id,
        name: target_mon.name.clone(),
        width: target_mon.width,
        height: target_mon.height,
        x: target_mon.x,
        y: target_mon.y,
        scale: target_mon.scale,
        transform: target_mon.transform,
        active_workspace_id: Some(target_ws_id),
        active_workspace_name: Some(target_ws_name.to_string()),
        focused: target_mon.focused,
    }];
    out
}

/// Run a per-layout hook (`on_enter` or `on_leave`) via `sh -c` with a 15s
/// bound so a misbehaving hook never blocks restore indefinitely.
pub fn run_layout_hook(
    phase: &str,
    layout_name: &str,
    cmd: &str,
    dry_run: bool,
    report: &mut Report,
) {
    let trimmed = cmd.trim();
    if trimmed.is_empty() {
        return;
    }
    let tag = format!("hook {phase} ({layout_name})");
    if dry_run {
        println!("# {tag}: {trimmed}");
        report.arranged.push((tag, format!("would run `{trimmed}`")));
        return;
    }
    let mut child = match std::process::Command::new("sh")
        .args(["-c", trimmed])
        .env("ENCORE_LAYOUT", layout_name)
        .env("ENCORE_HOOK", phase)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
    {
        Ok(c) => c,
        Err(e) => {
            report.notes.push((tag, format!("could not run hook: {e}")));
            return;
        }
    };
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if status.success() {
                    report.arranged.push((tag, format!("ran `{trimmed}`")));
                } else {
                    let mut err = String::new();
                    if let Some(mut s) = child.stderr.take() {
                        let _ = std::io::Read::read_to_string(&mut s, &mut err);
                    }
                    let msg = err.trim();
                    report.notes.push((
                        tag,
                        if msg.is_empty() {
                            format!("exited with {status}")
                        } else {
                            format!("exited with {status}: {msg}")
                        },
                    ));
                }
                return;
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    report.notes.push((tag, "timed out after 15s".into()));
                    return;
                }
                thread::sleep(Duration::from_millis(50));
            }
            Err(e) => {
                report.notes.push((tag, format!("wait failed: {e}")));
                return;
            }
        }
    }
}

/// [`switch`] with streaming progress events.
pub fn switch_with_progress(
    layout: &Layout,
    opts: &Options,
    save_previous: bool,
    mut on_progress: impl FnMut(RestoreEvent),
) -> Result<Report> {
    let _guard = if opts.dry_run {
        None
    } else {
        Some(crate::guard::RestoreGuard::acquire()?)
    };
    let mut report = Report::default();
    let cfg = crate::config::Config::load().unwrap_or_default();
    let live = hypr::clients()?;
    let live_monitors = hypr::monitors().unwrap_or_default();
    let connected: Option<Vec<String>> = (!live_monitors.is_empty())
        .then(|| live_monitors.iter().map(|m| m.name.clone()).collect());

    // Run `on_leave` of the outgoing active layout (if any and distinct).
    if opts.run_hooks {
        if let Some(prev_name) = crate::store::restored().filter(|n| n != &layout.name) {
            if let Ok(prev_layout) = crate::store::load(&prev_name) {
                if let Some(cmd) = prev_layout.on_leave.as_deref() {
                    run_layout_hook("on_leave", &prev_layout.name, cmd, opts.dry_run, &mut report);
                }
            }
        }
    }

    // Snapshot the outgoing session to `previous` so 1-click switch-back works
    // (including toggling back and forth via `encore switch previous`).
    if save_previous {
        if opts.dry_run {
            println!("# save current live session to `{}`", crate::store::PREVIOUS);
        } else if let Ok(prev) = crate::capture::snapshot_with(crate::store::PREVIOUS, &cfg) {
            if crate::watch::launchable_count(&prev) > 0 {
                if let Err(e) = crate::store::save(&prev) {
                    report.notes.push((
                        crate::store::PREVIOUS.into(),
                        format!("could not save rollback snapshot: {e:#}"),
                    ));
                }
            }
        }
    }

    let (to_close, to_reposition) = plan_switch_actions(layout, &live, &cfg);

    // 1. Gracefully close unrelated windows.
    if !to_close.is_empty() {
        on_progress(RestoreEvent::Closing {
            count: to_close.len(),
        });
        let mut closed_addrs: Vec<(String, String)> = Vec::new();
        for idx in to_close {
            let c = &live[idx];
            let lbl = if c.title.is_empty() {
                c.class.clone()
            } else {
                format!("{} ({})", c.class, c.title)
            };
            if opts.dry_run {
                println!("# close {lbl} ({})", c.address);
                report.closed.push(lbl);
            } else {
                match hypr::close_window(&c.address) {
                    Ok(()) => {
                        closed_addrs.push((c.address.clone(), lbl.clone()));
                        report.closed.push(lbl);
                    }
                    Err(e) => report
                        .notes
                        .push((lbl, format!("could not close window: {e:#}"))),
                }
            }
        }
        if !opts.dry_run && !closed_addrs.is_empty() {
            let mut waiter = WindowWaiter::new(Duration::from_millis(150));
            let deadline = Instant::now() + Duration::from_secs(3);
            while Instant::now() < deadline {
                let Ok(now) = hypr::clients() else { break };
                let remaining = closed_addrs
                    .iter()
                    .filter(|(a, _)| now.iter().any(|c| &c.address == a))
                    .count();
                if remaining == 0 {
                    break;
                }
                waiter.wait_until(deadline);
            }
            if let Ok(now) = hypr::clients() {
                for (a, lbl) in &closed_addrs {
                    if now.iter().any(|c| &c.address == a) {
                        report.notes.push((
                            lbl.clone(),
                            "still open after close request (may have unsaved changes)".into(),
                        ));
                    }
                }
            }
        }
    }

    // 2. Move shared kept windows into their target workspace/state.
    for (entry_idx, live_idx) in to_reposition {
        let w = &layout.windows[entry_idx];
        let c = &live[live_idx];
        let Ok(ws) = workspace_selector(w) else {
            continue;
        };
        if opts.dry_run {
            println!("# move {} to workspace {ws}", label(w));
            continue;
        }
        let mut effects =
            effects_for(w, &layout.monitors, connected.as_deref()).unwrap_or_default();
        clamp_floating_effects(&mut effects, w, &live_monitors);
        let size = effects.iter().find_map(|e| match e {
            Effect::Size(sw, sh) => Some((*sw, *sh)),
            _ => None,
        });
        let pos = effects.iter().find_map(|e| match e {
            Effect::Move(x, y) => Some((*x, *y)),
            _ => None,
        });
        let center = effects.contains(&Effect::Center);
        match hypr::apply_window_state(
            &c.address,
            &ws,
            w.floating,
            size,
            pos,
            center,
            w.pinned,
            w.fullscreen,
        ) {
            Ok(()) => report.moved.push((label(w), ws)),
            Err(e) => report
                .notes
                .push((label(w), format!("could not reposition kept window: {e:#}"))),
        }
    }

    // 3. Launch missing windows of the target layout, arrange, group, and focus.
    let mut switch_opts = opts.clone();
    switch_opts.missing_only = true;
    restore_inner(layout, &switch_opts, true, &mut on_progress, &mut report)?;
    Ok(report)
}

/// Non-disruptive live reflow for monitor-topology changes: moves currently
/// open windows that match `layout` back to their saved workspaces, monitors,
/// floating coordinates, and tiling without launching or closing any apps.
pub fn reflow_to_layout(layout: &Layout) -> Result<Report> {
    if crate::guard::restore_status() == crate::guard::RestoreStatus::Active {
        return Ok(Report::default());
    }
    let _guard = crate::guard::RestoreGuard::acquire()?;
    let mut report = Report::default();
    let live = hypr::clients()?;
    let live_monitors = hypr::monitors().unwrap_or_default();
    let connected: Option<Vec<String>> = (!live_monitors.is_empty())
        .then(|| live_monitors.iter().map(|m| m.name.clone()).collect());

    // First move any saved workspaces that migrated onto another monitor (e.g.
    // after unplug or suspend/resume) back onto their saved connected monitor.
    let moved_ws = ensure_workspace_monitors(layout, &live_monitors);
    for (ws, mon) in moved_ws {
        report
            .arranged
            .push((format!("workspace {ws}"), format!("moved back to {mon}")));
    }

    let entries: Vec<(usize, &WindowEntry)> = layout
        .windows
        .iter()
        .enumerate()
        .filter(|(_, w)| !w.disabled)
        .collect();
    let entry_refs: Vec<&WindowEntry> = entries.iter().map(|(_, w)| *w).collect();
    let matches = match_present(&entry_refs, &live);
    let mut assigned: Vec<(usize, String)> = Vec::new();
    let mut touched: Vec<&WindowEntry> = Vec::new();

    for ((entry_idx, w), m) in entries.into_iter().zip(matches) {
        let Some(live_idx) = m else { continue };
        let c = &live[live_idx];
        assigned.push((entry_idx, c.address.clone()));
        let Ok(ws) = workspace_selector(w) else {
            continue;
        };
        let cur_mon = live_monitors
            .iter()
            .find(|mon| mon.id == c.monitor)
            .map(|mon| mon.name.as_str())
            .unwrap_or("");
        let wrong_ws = !same_workspace(w, c.workspace.id, &c.workspace.name);
        let wrong_mon = !w.monitor.is_empty() && cur_mon != w.monitor;
        let wrong_state =
            c.floating != w.floating || c.pinned != w.pinned || c.fullscreen != w.fullscreen;
        if wrong_ws || wrong_mon || wrong_state || floating_geometry_differs(w, c) {
            let mut effects =
                effects_for(w, &layout.monitors, connected.as_deref()).unwrap_or_default();
            clamp_floating_effects(&mut effects, w, &live_monitors);
            let size = effects.iter().find_map(|e| match e {
                Effect::Size(sw, sh) => Some((*sw, *sh)),
                _ => None,
            });
            let pos = effects.iter().find_map(|e| match e {
                Effect::Move(x, y) => Some((*x, *y)),
                _ => None,
            });
            let center = effects.contains(&Effect::Center);
            if hypr::apply_window_state(
                &c.address,
                &ws,
                w.floating,
                size,
                pos,
                center,
                w.pinned,
                w.fullscreen,
            )
            .is_ok()
            {
                report.moved.push((label(w), ws));
                touched.push(w);
            }
        }
    }
    if !touched.is_empty() || !report.arranged.is_empty() {
        let mut noop = |_| {};
        if !touched.is_empty() {
            // Re-check workspace monitors in case moving windows recreated an
            // empty workspace on the wrong output.
            for (ws, mon) in ensure_workspace_monitors(layout, &live_monitors) {
                report
                    .arranged
                    .push((format!("workspace {ws}"), format!("moved back to {mon}")));
            }
            arrange(layout, &touched, &assigned, true, &mut noop, &mut report);
            restore_groups(layout, &assigned, &mut noop, &mut report);
        }
        restore_active_workspaces(layout, &live_monitors);
    }
    Ok(report)
}

/// Ensure every non-special workspace referenced in `layout` sits on its saved
/// monitor whenever that monitor is currently connected. Returns `(ws, monitor)`
/// pairs that were moved.
fn ensure_workspace_monitors(
    layout: &Layout,
    live_monitors: &[hypr::Monitor],
) -> Vec<(String, String)> {
    if live_monitors.len() < 2 {
        return Vec::new();
    }
    let Ok(live_ws) = hypr::workspaces() else {
        return Vec::new();
    };
    let mut want = std::collections::BTreeMap::new();
    for w in &layout.windows {
        if w.disabled || w.monitor.is_empty() || is_special(w) {
            continue;
        }
        if !live_monitors.iter().any(|m| m.name == w.monitor) {
            continue;
        }
        if let Ok(sel) = workspace_selector(w) {
            want.entry(sel).or_insert(w);
        }
    }
    let mut moved = Vec::new();
    for (sel, w) in want {
        if let Some(cur) = live_ws.iter().find(|ws| same_workspace(w, ws.id, &ws.name)) {
            if !cur.monitor.is_empty() && cur.monitor != w.monitor {
                if hypr::move_workspace_to_monitor(&sel, &w.monitor).is_ok() {
                    moved.push((sel, w.monitor.clone()));
                }
            }
        }
    }
    moved
}

fn restore_inner(
    layout: &Layout,
    opts: &Options,
    force_focus_workspaces: bool,
    on_progress: &mut impl FnMut(RestoreEvent),
    report: &mut Report,
) -> Result<()> {
    // Live window of each layout entry that has one: (entry index, address).
    let mut assigned: Vec<(usize, String)> = Vec::new();

    // Live state, read once up front. `--missing` cannot work without the
    // client list; the placement fallback just turns itself off.
    let fixup_wanted = !opts.dry_run && !opts.fixup.is_zero();
    let baseline: Option<Vec<Client>> = if opts.missing_only {
        Some(hypr::clients()?)
    } else if fixup_wanted {
        hypr::clients().ok()
    } else {
        None
    };
    let live_monitors: Vec<hypr::Monitor> = hypr::monitors().unwrap_or_default();
    let connected: Option<Vec<String>> = (!live_monitors.is_empty())
        .then(|| live_monitors.iter().map(|m| m.name.clone()).collect());
    let fresh_session = baseline
        .as_ref()
        .is_some_and(|cs| cs.iter().all(|c| !c.mapped));

    // The session is now on its way to this layout: tell `encore restored`
    // (the bar widget) right away rather than after the fix-up wait. Best
    // effort; a failed note must not stop the restore.
    if !opts.dry_run {
        if let Err(e) = crate::store::record_restored(&layout.name) {
            eprintln!(
                "encore: recording `{}` as restored failed: {e:#}",
                layout.name
            );
        }
    }

    // Entries that would be launched, in layout order.
    let mut candidates: Vec<&WindowEntry> = Vec::new();
    for w in &layout.windows {
        match skip_reason(w) {
            Some(why) => report.skipped.push((label(w), why.into())),
            None => candidates.push(w),
        }
    }

    if opts.missing_only {
        let live = baseline.as_deref().unwrap_or(&[]);
        let present = match_present(&candidates, live);
        let mut keep = Vec::new();
        for (w, m) in candidates.into_iter().zip(present) {
            match m {
                Some(j) => {
                    let c = &live[j];
                    assigned.push((index_of(layout, w), c.address.clone()));
                    report.skipped.push((
                        label(w),
                        format!(
                            "already running ({} on workspace {})",
                            c.class, c.workspace.name
                        ),
                    ));
                }
                None => keep.push(w),
            }
        }
        candidates = keep;
    }

    // Snapshot live executables once when non-terminal candidates might hand
    // off to an already-running process (e.g. Omarchy's prewarmed Chrome).
    let initial_exes: Vec<String> = if !opts.dry_run
        && candidates
            .iter()
            .any(|w| !w.secondary && w.launch.terminal.is_none() && w.launch.command.is_none())
    {
        live_exes()
    } else {
        Vec::new()
    };
    // Launch independent non-running apps first, then already-running apps
    // (which wait on a hand-off), then late apps (web apps, secondary windows).
    // Within each tier, preserve workspace and left-to-right (`at[0]`, `at[1]`)
    // order so `scrolling` workspaces map columns in their saved order.
    candidates.sort_by_key(|w| {
        let late = launches_late(w);
        let running = !late
            && !opts.dry_run
            && program_running(w, initial_exes.iter().map(String::as_str));
        (late, running, w.workspace_id, w.at[0], w.at[1])
    });
    let mut clean_exit = CleanExit::new(&candidates, report);
    let mut waiter = if opts.dry_run {
        None
    } else {
        Some(WindowWaiter::new(HANDOFF_POLL))
    };

    // Windows that are not the window of a launch: those open before it,
    // and those already found for one. `None` (dry run, or the client list
    // could not be read) turns the hand-off waits off.
    let mut known: Option<HashSet<String>> = if opts.dry_run {
        None
    } else {
        baseline
            .as_ref()
            .map(|b| b.iter().map(|c| c.address.clone()).collect())
            .or_else(|| {
                hypr::clients()
                    .ok()
                    .map(|cs| cs.into_iter().map(|c| c.address).collect())
            })
    };
    let mut launched: Vec<&WindowEntry> = Vec::new();
    // Entries whose window was already discovered or already timed out during
    // a hand-off wait, so `fix_placement` does not wait for them a second time.
    let mut skip_fixup: HashSet<usize> = HashSet::new();
    // Per candidate: launched, and its process known to be up.
    let mut started = vec![false; candidates.len()];
    let mut up = vec![false; candidates.len()];
    let total = candidates.len();
    for k in 0..candidates.len() {
        let w = candidates[k];
        let Some(cmd) = (if opts.dry_run {
            w.shell_command()
        } else {
            w.restore_command()
        }) else {
            continue;
        };
        let mut effects = match effects_for(w, &layout.monitors, connected.as_deref()) {
            Ok(e) => e,
            Err(why) => {
                report.failed.push((label(w), why));
                continue;
            }
        };
        clamp_floating_effects(&mut effects, w, &live_monitors);
        let rules = exec_rules(&effects);
        clean_exit.before_launch(w, opts.dry_run, report);
        let leader = handoff_leader(&candidates, &started, k);
        let mut leader_just_up = false;
        if let Some(j) = leader {
            if opts.dry_run {
                println!("# after a window of {} has appeared", label(candidates[j]));
            } else if let (false, Some(known), Some(waiter)) =
                (up[j], known.as_mut(), waiter.as_mut())
            {
                on_progress(RestoreEvent::WaitingHandoff {
                    label: label(candidates[j]),
                });
                leader_just_up = true;
                if let Some(addr) = wait_for_window(
                    &Expect::of(candidates[j], true),
                    known,
                    HANDOFF_READY_TIMEOUT,
                    waiter,
                ) {
                    if !leader_has_secondary(layout, candidates[j]) {
                        let entry_idx = index_of(layout, candidates[j]);
                        if !assigned.iter().any(|(e, _)| *e == entry_idx) {
                            assigned.push((entry_idx, addr));
                            skip_fixup.insert(entry_idx);
                        }
                    }
                } else {
                    report.notes.push((
                        label(w),
                        format!(
                            "{} showed no window within {} s; launched anyway",
                            label(candidates[j]),
                            HANDOFF_READY_TIMEOUT.as_secs()
                        ),
                    ));
                }
                up[j] = true;
            }
        }
        // A secondary window asks the app this restore just started for one
        // more window. Apps that reopen their windows by themselves (VS
        // Code, or Firefox set to restore its session) may already have
        // done so; then that window is this entry's, and asking for another
        // would make a duplicate. It is left to the placement fallback,
        // like a browser's other windows.
        if let (true, Some(_)) = (w.secondary, leader) {
            if opts.dry_run {
                println!("# unless {} has reopened it by itself", w.class);
            } else if let Some(known) = known.as_mut() {
                if leader_just_up {
                    thread::sleep(SELF_REOPEN_SETTLE);
                }
                let now = hypr::clients().unwrap_or_default();
                if let Some(a) = find_new_window(&Expect::of(w, false), known, &now, &read_exe) {
                    known.insert(a);
                    report
                        .skipped
                        .push((label(w), "the app reopened it by itself".into()));
                    continue;
                }
            }
        }
        // Handed off: the window will be mapped by the leader's process, out
        // of reach of the exec rules. A temporary rule on its class places
        // it instead, from just before the launch until its window has been
        // found or the waits below have run out (dropping it turns it off on
        // every way out of this iteration). Without the waits (no client
        // list) there is nothing to bound it by, so there is no rule then.
        // If it cannot be installed, the placement fallback moves the window
        // after it maps, as before. A secondary window's command is always
        // handed off: to the process launched for the first window, or to
        // one already running (`--missing`).
        // So is a launch whose program is already running without a window
        // for this entry: placed by exec rules alone, its window would show
        // on the current workspace until the placement fallback moved it.
        let is_single_instance_terminal = w.launch.terminal.is_some()
            && (cmd.contains("footclient")
                || cmd.contains("--single-instance")
                || cmd.contains("--gtk-single-instance=true"));
        let needs_running_check = leader.is_none()
            && !w.secondary
            && !opts.dry_run
            && (w.launch.terminal.is_none() || is_single_instance_terminal)
            && w.launch.command.is_none()
            && w.launch.argv.first().is_some_and(|a| !a.is_empty());
        let already_running = needs_running_check
            && (program_running(w, initial_exes.iter().map(String::as_str))
                || program_running(w, live_exes().iter().map(String::as_str)));
        let handed_off = leader.is_some() || w.secondary || already_running;
        let mut handoff_rule = None;
        if handed_off {
            if opts.dry_run {
                println!("# window rule {}", handoff_rule_preview(w, &effects));
            } else if known.is_some() {
                match HandoffRule::install(w, &effects) {
                    Ok(r) => handoff_rule = Some(r),
                    Err(e) => report.notes.push((
                        label(w),
                        format!(
                            "no temporary window rule ({e:#}); it is moved to its workspace after it maps"
                        ),
                    )),
                }
            }
        }
        on_progress(RestoreEvent::Launching {
            index: k + 1,
            total,
            label: label(w),
        });
        if opts.dry_run {
            println!("exec [{rules}] {cmd}");
        } else {
            if let Err(e) = hypr::exec_with_rules(&rules, &cmd) {
                report.failed.push((label(w), format!("{e:#}")));
                continue;
            }
            let mut waited_for_handoff = false;
            if let (true, Some(known), Some(waiter)) = (handed_off, known.as_mut(), waiter.as_mut())
            {
                waited_for_handoff = true;
                // Handed off: check that the window came, and try once more
                // if it did not. Not for a secondary window: it asked a
                // running app for a window, which only takes long when the
                // app is busy, and asking twice could open two. Nor for a
                // non-browser `already_running` app, which might just be a
                // slow new process. A running Chromium browser (e.g.
                // Omarchy's prewarm service at login) drops hand-offs while
                // it is still starting up, so retrying once recovers from
                // that race.
                let want = Expect::of(w, false);
                let secs = HANDOFF_WINDOW_TIMEOUT.as_secs();
                let mut found_addr =
                    wait_for_window(&want, known, HANDOFF_WINDOW_TIMEOUT, waiter);
                let no_retry = w.secondary || (already_running && w.launch.browser.is_none());
                if found_addr.is_none() && no_retry {
                    report.notes.push((
                        label(w),
                        format!("no window within {secs} s; not launched again, so that it cannot open twice"),
                    ));
                } else if found_addr.is_none() {
                    let again = hypr::exec_with_rules(&rules, &cmd).map(|()| {
                        wait_for_window(&want, known, HANDOFF_WINDOW_TIMEOUT, waiter)
                    });
                    report.notes.push((
                        label(w),
                        match again {
                            Ok(Some(addr)) => {
                                found_addr = Some(addr);
                                format!("no window within {secs} s; launched again, which worked")
                            }
                            Ok(None) => format!(
                                "no window within {secs} s; launched again, still no window after {secs} s"
                            ),
                            Err(e) => format!(
                                "no window within {secs} s; launching it again failed: {e:#}"
                            ),
                        },
                    ));
                }
                let entry_idx = index_of(layout, w);
                if let Some(addr) = found_addr {
                    // Only skip fixup when the temporary rule placed it and
                    // this isn't a multi-window leader whose first mapped
                    // window may belong to a sibling secondary entry (e.g. a
                    // prewarmed Chromium session restore).
                    if handoff_rule.is_some() && !leader_has_secondary(layout, w) {
                        assigned.push((entry_idx, addr));
                        skip_fixup.insert(entry_idx);
                    }
                } else {
                    // Already waited 10-20s with no window; don't burn another
                    // 20s in fix_placement waiting for the same missing window.
                    skip_fixup.insert(entry_idx);
                }
                up[k] = true;
            }
            if let Some(r) = handoff_rule.take() {
                if let Err(e) = r.disable() {
                    report.notes.push((
                        label(w),
                        format!(
                            "turning its temporary window rule off failed ({e:#}); Hyprland turns it off within {} s",
                            HANDOFF_RULE_EXPIRY.as_secs()
                        ),
                    ));
                }
            }
            if !waited_for_handoff && k + 1 < candidates.len() && !opts.stagger.is_zero() {
                thread::sleep(opts.stagger);
            }
        }
        started[k] = true;
        report.launched.push(label(w));
        launched.push(w);
    }

    if let (true, Some(before)) = (fixup_wanted, baseline) {
        let resolved = fix_placement(
            layout,
            &launched,
            &skip_fixup,
            &assigned,
            before,
            &live_monitors,
            opts.fixup,
            waiter.as_mut(),
            on_progress,
            report,
        );
        let arrange_list = arrange_entries(layout, &launched, &resolved);
        assigned.extend(resolved);
        for (ws, mon) in ensure_workspace_monitors(layout, &live_monitors) {
            report
                .arranged
                .push((format!("workspace {ws}"), format!("moved to {mon}")));
        }
        if opts.arrange && (!launched.is_empty() || force_focus_workspaces) {
            arrange(
                layout,
                &arrange_list,
                &assigned,
                opts.arrange_on_screen,
                on_progress,
                report,
            );
        }
        restore_groups(layout, &assigned, on_progress, report);
    }
    if crate::config::Config::load()
        .map(|c| c.restore_herdr_sessions)
        .unwrap_or(true)
    {
        for w in layout.windows.iter().filter(|w| !w.disabled) {
            if let Some(hint) = &w.launch.herdr {
                crate::herdr::restore_panes(hint, opts.dry_run, report);
            }
        }
    }
    if (fresh_session || force_focus_workspaces) && !opts.dry_run {
        restore_active_workspaces(layout, &live_monitors);
    }
    if opts.run_hooks {
        if let Some(cmd) = layout.on_enter.as_deref() {
            run_layout_hook("on_enter", &layout.name, cmd, opts.dry_run, report);
        }
    }
    Ok(())
}

/// Restore Hyprland tab groups recorded in `layout` (`WindowEntry.group` +
/// `group_index`) once windows are placed on their workspaces.
fn restore_groups(
    layout: &Layout,
    assigned: &[(usize, String)],
    on_progress: &mut impl FnMut(RestoreEvent),
    report: &mut Report,
) {
    let mut groups: std::collections::BTreeMap<(i32, u32), Vec<(usize, usize)>> =
        std::collections::BTreeMap::new();
    for (idx, w) in layout.windows.iter().enumerate() {
        if w.disabled {
            continue;
        }
        if let Some(gid) = w.group {
            groups
                .entry((w.workspace_id, gid))
                .or_default()
                .push((w.group_index.unwrap_or(0), idx));
        }
    }
    if groups.is_empty() {
        return;
    }
    let Ok(live) = hypr::clients() else { return };
    let mut todo: Vec<(i32, Vec<String>)> = Vec::new();
    for ((ws_id, _gid), mut members) in groups {
        members.sort_by_key(|(tab_idx, entry_idx)| (*tab_idx, *entry_idx));
        let mut addrs: Vec<String> = Vec::new();
        for (_, entry_idx) in members {
            if let Some((_, addr)) = assigned.iter().find(|(e, _)| *e == entry_idx) {
                if live.iter().any(|c| &c.address == addr && c.mapped) && !addrs.contains(addr) {
                    addrs.push(addr.clone());
                }
            }
        }
        if addrs.len() < 2 {
            continue;
        }
        // Skip if all members already belong to the same live Hyprland group.
        let already_grouped = live
            .iter()
            .find(|c| c.address == addrs[0])
            .is_some_and(|c| addrs.iter().all(|a| c.grouped.contains(a)));
        if !already_grouped {
            todo.push((ws_id, addrs));
        }
    }
    if todo.is_empty() {
        return;
    }
    on_progress(RestoreEvent::Grouping { groups: todo.len() });
    for (ws_id, addrs) in todo {
        let ws = format!("workspace {ws_id}");
        match hypr::group_windows(&addrs) {
            Ok(()) => report
                .arranged
                .push((ws, format!("grouped {} windows into tabs", addrs.len()))),
            Err(e) => report
                .notes
                .push((ws, format!("grouping {} windows failed: {e:#}", addrs.len()))),
        }
    }
}

/// Clamp floating window `Move` coordinates so a window saved on a larger or
/// differently scaled monitor is not placed off-screen on the live monitor.
fn clamp_floating_effects(
    effects: &mut [Effect],
    w: &WindowEntry,
    live_monitors: &[hypr::Monitor],
) {
    if !w.floating {
        return;
    }
    let (m, unplugged_fallback) = match live_monitors.iter().find(|m| m.name == w.monitor) {
        Some(m) => (m, false),
        None => match live_monitors
            .iter()
            .find(|m| m.focused)
            .or_else(|| live_monitors.first())
        {
            Some(m) => (m, true),
            None => return,
        },
    };
    let box_m = monitor_box(m);
    let mut max_w = (box_m.w.round() as i32).max(1);
    let mut max_h = (box_m.h.round() as i32).max(1);
    if unplugged_fallback {
        // Leave comfortable breathing room on a smaller fallback display
        // (e.g. shutting down docked on a 2560×1440 monitor and booting on a
        // 1500×1000 laptop panel).
        max_w = (max_w - 32).max(320).min(max_w);
        max_h = (max_h - 64).max(240).min(max_h);
    }
    let win_w = w.size[0].clamp(1, max_w);
    let win_h = w.size[1].clamp(1, max_h);
    for e in effects.iter_mut() {
        match e {
            Effect::Size(sw, sh) => {
                *sw = (*sw).clamp(1, max_w);
                *sh = (*sh).clamp(1, max_h);
            }
            Effect::Move(x, y) => {
                *x = (*x).clamp(0, (max_w - win_w).max(0));
                *y = (*y).clamp(0, (max_h - win_h).max(0));
            }
            _ => {}
        }
    }
}

fn active_workspace_selector(id: Option<i32>, name: Option<&str>) -> Option<String> {
    let id = id?;
    if id <= 0 && name.is_none() {
        return None;
    }
    workspace_selector_for(id, name.unwrap_or_default()).ok()
}

/// Restore the active workspace per connected monitor (and focus the saved
/// focused monitor) after a fresh-session restore.
fn restore_active_workspaces(layout: &Layout, live_monitors: &[hypr::Monitor]) {
    let mut focused_mon: Option<&str> = None;
    for saved in &layout.monitors {
        if !live_monitors.iter().any(|m| m.name == saved.name) {
            continue;
        }
        let sel = active_workspace_selector(
            saved.active_workspace_id,
            saved.active_workspace_name.as_deref(),
        );

        if let Some(ws) = sel {
            if live_monitors.len() > 1 {
                let _ = hypr::focus_monitor(&saved.name);
            }
            let _ = hypr::focus_workspace(&ws);
            if saved.focused {
                focused_mon = Some(&saved.name);
            }
        }
    }
    if live_monitors.len() > 1 {
        if let Some(m) = focused_mon {
            let _ = hypr::focus_monitor(m);
        }
    }
}

/// Marks the profiles of each browser user-data directory as cleanly exited
/// before that browser's first launch, so its own session restore reopens
/// the tabs without asking (see [`crate::profile`]). Once per directory;
/// never fails the restore, problems end up in the report's notes.
struct CleanExit {
    /// `None` when turned off in the config, or nothing to do.
    config_home: Option<PathBuf>,
    done: HashSet<PathBuf>,
    /// Cached snapshot of running Chromium-family browser processes so we
    /// scan `/proc` once instead of twice per user-data directory.
    procs: Option<Vec<(i32, Vec<String>, Option<String>)>>,
}

impl CleanExit {
    fn new(candidates: &[&WindowEntry], report: &mut Report) -> Self {
        let mut config_home = None;
        if candidates.iter().any(|w| w.launch.browser.is_some()) {
            match crate::config::Config::load() {
                Ok(c) if c.mark_browser_clean_exit => {
                    config_home = crate::profile::chromium_config_home()
                }
                Ok(_) => {}
                Err(e) => report.notes.push((
                    "browser profiles".into(),
                    format!("not marked as cleanly exited: {e:#}"),
                )),
            }
        }
        Self {
            config_home,
            done: HashSet::new(),
            procs: None,
        }
    }

    fn before_launch(&mut self, w: &WindowEntry, dry_run: bool, report: &mut Report) {
        let Some(home) = &self.config_home else {
            return;
        };
        if w.launch.browser.is_none() {
            return;
        }
        let argv = &w.launch.argv;
        let Some(dir) = crate::profile::user_data_dir(argv, w.launch.cwd.as_deref(), home) else {
            return;
        };
        if !self.done.insert(dir.clone()) {
            return;
        }
        let procs = self
            .procs
            .get_or_insert_with(crate::profile::live_browser_processes);
        // The browser is already up (`--missing`, or a web app of a running
        // browser): nothing to do, and nothing to report.
        if crate::profile::process_using(&dir, procs, home).is_some() {
            return;
        }
        let program = argv.first().map(String::as_str).unwrap_or("");
        match crate::profile::mark_clean_exit_with_procs(&dir, program, home, procs, dry_run) {
            Err(why) => report.notes.push((label(w), why)),
            Ok(outcomes) => {
                for o in outcomes {
                    match o {
                        crate::profile::Outcome::Marked { prefs, was } => {
                            let prefs = prefs.display().to_string();
                            if dry_run {
                                println!("# mark {prefs} as cleanly exited (exit_type {was})");
                            }
                            report.profiles_marked.push((prefs, was));
                        }
                        crate::profile::Outcome::Clean { .. } => {}
                        crate::profile::Outcome::NotMarked { prefs, why } => report.notes.push((
                            label(w),
                            format!("{} not marked as cleanly exited: {why}", prefs.display()),
                        )),
                    }
                }
            }
        }
    }
}

/// Position of an entry (a reference into `layout.windows`) in the layout.
fn index_of(layout: &Layout, w: &WindowEntry) -> usize {
    layout
        .windows
        .iter()
        .position(|x| std::ptr::eq(x, w))
        .expect("entry belongs to the layout")
}

/// Placement fallback: for up to `timeout`, move windows of launched entries
/// that mapped outside their workspace. Also covers the `secondary` entries
/// of a launched process that were not launched themselves (a browser's
/// other windows that its own session restore reopens, or an app's that it
/// reopened by itself). Returns the window found for each entry, as (entry
/// index, address).
#[allow(clippy::too_many_arguments)]
fn fix_placement(
    layout: &Layout,
    launched: &[&WindowEntry],
    skip_fixup: &HashSet<usize>,
    already_assigned: &[(usize, String)],
    before: Vec<Client>,
    live_monitors: &[hypr::Monitor],
    timeout: Duration,
    waiter: Option<&mut WindowWaiter>,
    on_progress: &mut impl FnMut(RestoreEvent),
    report: &mut Report,
) -> Vec<(usize, String)> {
    let launched_pids: HashSet<i32> = launched.iter().map(|w| w.pid).filter(|p| *p > 0).collect();
    let mut pending: Vec<Pending> = Vec::new();
    let expected = launched
        .iter()
        .copied()
        .chain(layout.windows.iter().filter(|w| {
            w.secondary
                && !w.disabled
                && launched_pids.contains(&w.pid)
                && !launched.iter().any(|l| std::ptr::eq(*l, *w))
        }));
    for w in expected {
        let entry = index_of(layout, w);
        if skip_fixup.contains(&entry) {
            continue;
        }
        // Entries whose selector fails were reported when launching.
        if let Ok(selector) = workspace_selector(w) {
            pending.push(Pending {
                entry,
                label: label(w),
                class: w.class.clone(),
                initial_class: w.initial_class.clone(),
                title: w.title.clone(),
                workspace_id: w.workspace_id,
                workspace_name: w.workspace_name.clone(),
                selector,
                window_order: w.window_order,
            });
        }
    }
    if pending.is_empty() {
        return Vec::new();
    }
    on_progress(RestoreEvent::Fixup {
        pending: pending.len(),
    });
    let connected: Option<Vec<String>> = (!live_monitors.is_empty())
        .then(|| live_monitors.iter().map(|m| m.name.clone()).collect());

    // Last move error per pending entry. A failed move leaves the entry
    // pending: the window may have been a splash screen that closed before
    // the move, and the real one is still to come.
    let mut errors: Vec<Option<String>> = vec![None; pending.len()];
    let mut resolved = Vec::new();
    let mut seen = before;
    for (_, addr) in already_assigned {
        if !seen.iter().any(|c| c.address == *addr) {
            seen.push(Client {
                address: addr.clone(),
                ..Default::default()
            });
        }
    }
    let mut fallback_waiter = if waiter.is_none() {
        Some(WindowWaiter::new(FIXUP_POLL))
    } else {
        None
    };
    let mut waiter = waiter.or(fallback_waiter.as_mut());
    let start = Instant::now();
    let title_settle_until = start + Duration::from_secs(6).min(timeout / 2);
    let deadline = start + timeout;
    let mut first_pass = true;
    while !pending.is_empty() && Instant::now() < deadline {
        if !first_pass {
            let wake_limit = if Instant::now() < title_settle_until {
                deadline.min(title_settle_until)
            } else {
                deadline
            };
            if let Some(w) = waiter.as_deref_mut() {
                w.wait_until(wake_limit);
            } else {
                thread::sleep(FIXUP_POLL);
            }
        }
        first_pass = false;
        let Ok(now) = hypr::clients() else { continue };
        let defer = Instant::now() < title_settle_until;
        let placements = correspond_with_options(&pending, &seen, &now, defer);
        let mut done = vec![false; pending.len()];
        for p in placements {
            match p {
                Placement::InPlace {
                    pending: i,
                    address,
                } => {
                    done[i] = true;
                    resolved.push((pending[i].entry, address.clone()));
                    seen.push(Client {
                        address,
                        ..Default::default()
                    });
                }
                Placement::Move {
                    pending: i,
                    address,
                    workspace,
                } => {
                    let w = &layout.windows[pending[i].entry];
                    let mut effects =
                        effects_for(w, &layout.monitors, connected.as_deref()).unwrap_or_default();
                    clamp_floating_effects(&mut effects, w, live_monitors);
                    let size = effects.iter().find_map(|e| match e {
                        Effect::Size(sw, sh) => Some((*sw, *sh)),
                        _ => None,
                    });
                    let pos = effects.iter().find_map(|e| match e {
                        Effect::Move(x, y) => Some((*x, *y)),
                        _ => None,
                    });
                    let center = effects.contains(&Effect::Center);
                    match hypr::apply_window_state(
                        &address,
                        &workspace,
                        w.floating,
                        size,
                        pos,
                        center,
                        w.pinned,
                        w.fullscreen,
                    ) {
                        Ok(()) => {
                            done[i] = true;
                            resolved.push((pending[i].entry, address.clone()));
                            report.moved.push((pending[i].label.clone(), workspace));
                        }
                        Err(e) => {
                            errors[i] = Some(format!(
                                "launched, but moving it to workspace {workspace} failed: {e:#}"
                            ))
                        }
                    }
                    seen.push(Client {
                        address,
                        ..Default::default()
                    });
                }
            }
        }
        let keep: Vec<bool> = done.iter().map(|d| !d).collect();
        let mut k = keep.iter();
        pending.retain(|_| *k.next().unwrap());
        let mut k = keep.iter();
        errors.retain(|_| *k.next().unwrap());
    }
    for (p, e) in pending.iter().zip(errors) {
        if let Some(e) = e {
            report.failed.push((p.label.clone(), e));
        }
    }
    resolved
}

fn same_workspace(w: &WindowEntry, id: i32, name: &str) -> bool {
    workspace_matches(w.workspace_id, &w.workspace_name, id, name)
}

/// Rebuild the tiling of every workspace that got a tiled window, so that
/// the tiled windows match their saved geometry. Only acts on dwindle
/// workspaces that are not on screen; see [`crate::tiling`] for how.
fn arrange(
    layout: &Layout,
    launched: &[&WindowEntry],
    assigned: &[(usize, String)],
    on_screen: bool,
    on_progress: &mut impl FnMut(RestoreEvent),
    report: &mut Report,
) {
    let mut targets: Vec<(i32, String)> = Vec::new();
    for w in launched.iter().filter(|w| !w.floating) {
        let key = (w.workspace_id, w.workspace_name.clone());
        if !targets.contains(&key) {
            targets.push(key);
        }
    }
    if targets.is_empty() {
        return;
    }
    on_progress(RestoreEvent::Arranging {
        workspaces: targets.len(),
    });
    // Only settle before reading geometry if at least one target workspace has
    // 2+ saved tiled windows to rebuild.
    let needs_settle = targets.iter().any(|(id, name)| {
        layout
            .windows
            .iter()
            .filter(|w| same_workspace(w, *id, name) && !w.floating && !w.disabled)
            .count()
            >= 2
    });
    if needs_settle {
        thread::sleep(ARRANGE_SETTLE);
    }
    let cfg = match hypr::dwindle_config() {
        Ok(c) => c,
        Err(e) => {
            report.not_arranged.push((
                "tiling".into(),
                format!("reading the dwindle settings failed: {e:#}"),
            ));
            return;
        }
    };
    for (id, name) in targets {
        let ws = format!(
            "workspace {}",
            if id > 0 {
                id.to_string()
            } else {
                name.clone()
            }
        );
        match arrange_workspace(layout, id, &name, assigned, &cfg, on_screen) {
            Ok((done, off)) => {
                report.arranged.push((ws.clone(), done));
                for (label, why) in off {
                    report.not_arranged.push((format!("{ws}: {label}"), why));
                }
            }
            Err(why) => report.not_arranged.push((ws, why)),
        }
    }
}

/// Rebuild one workspace. Returns what was done and the windows that still
/// differ from their saved geometry, or why nothing was done.
fn arrange_workspace(
    layout: &Layout,
    id: i32,
    name: &str,
    assigned: &[(usize, String)],
    cfg: &tiling::DwindleConfig,
    on_screen: bool,
) -> Result<(String, Vec<(String, String)>), String> {
    let saved: Vec<usize> = (0..layout.windows.len())
        .filter(|&i| {
            let w = &layout.windows[i];
            same_workspace(w, id, name) && !w.floating && !w.disabled
        })
        .collect();
    let saved_layout = saved
        .iter()
        .find_map(|&i| layout.windows[i].tiled_layout.as_deref());
    let err = |e: anyhow::Error| format!("{e:#}");
    for attempt in 1..=ARRANGE_ATTEMPTS {
        let clients = hypr::clients().map_err(err)?;
        let workspaces = hypr::workspaces().map_err(err)?;
        let monitors = hypr::monitors().map_err(err)?;
        let Some(ws) = workspaces
            .iter()
            .find(|ws| workspace_matches(id, name, ws.id, &ws.name))
        else {
            return Err("the workspace is gone".into());
        };
        // Restore the workspace's saved layout mode (e.g. `scrolling`,
        // `master`, `dwindle`) when the live workspace uses a different one.
        let mut active_layout = ws.tiled_layout.as_str();
        if let Some(want_layout) = saved_layout {
            if !want_layout.is_empty() && !active_layout.is_empty() && active_layout != want_layout {
                let ws_sel = if id > 0 {
                    id.to_string()
                } else {
                    name.to_string()
                };
                if hypr::set_workspace_layout(&ws_sel, want_layout).is_ok() {
                    active_layout = want_layout;
                }
            }
        }
        // Handle `scrolling` and `master` layouts cleanly instead of failing.
        if active_layout == "scrolling" {
            let live: Vec<&Client> = clients
                .iter()
                .filter(|c| c.mapped && !c.floating && on_workspace(ws.id, &ws.name, c))
                .collect();
            let mon_max_w = monitors
                .iter()
                .find(|m| m.name == ws.monitor)
                .map(|m| monitor_box(m).w as i32)
                .unwrap_or(i32::MAX);
            let mut resized = 0usize;
            for &i in &saved {
                let Some((_, addr)) = assigned.iter().find(|(e, _)| *e == i) else {
                    continue;
                };
                let Some(c) = live.iter().find(|c| &c.address == addr) else {
                    continue;
                };
                let want_w = layout.windows[i].size[0].min(mon_max_w);
                if want_w > 0 && c.size[1] > 0 && (c.size[0] - want_w).abs() > 8 {
                    if hypr::resize_window(&c.address, want_w, c.size[1]).is_ok() {
                        resized += 1;
                    }
                }
            }
            let summary = if resized > 0 {
                format!(
                    "scrolling layout ({} window(s), {resized} column width(s) restored)",
                    live.len()
                )
            } else {
                format!("scrolling layout ({} window(s))", live.len())
            };
            return Ok((summary, Vec::new()));
        }
        if active_layout == "master" {
            let live: Vec<&Client> = clients
                .iter()
                .filter(|c| c.mapped && !c.floating && on_workspace(ws.id, &ws.name, c))
                .collect();
            let pairs: Vec<(usize, &Client)> = saved
                .iter()
                .filter_map(|&i| {
                    let (_, addr) = assigned.iter().find(|(e, _)| *e == i)?;
                    live.iter().find(|c| &c.address == addr).map(|c| (i, *c))
                })
                .collect();
            if pairs.len() >= 2 {
                // Saved master is the leftmost (largest area on ties) window.
                let saved_master = pairs
                    .iter()
                    .min_by_key(|(i, _)| {
                        let w = &layout.windows[*i];
                        (w.at[0], -(w.size[0] as i64 * w.size[1] as i64))
                    })
                    .map(|(_, c)| c.address.as_str());
                let live_master = live
                    .iter()
                    .min_by_key(|c| (c.at[0], -(c.size[0] as i64 * c.size[1] as i64)))
                    .map(|c| c.address.as_str());
                if let (Some(want_m), Some(cur_m)) = (saved_master, live_master) {
                    if want_m != cur_m {
                        let _ = hypr::swap_with_master(want_m);
                        return Ok((
                            format!("master layout ({} windows, master restored)", pairs.len()),
                            Vec::new(),
                        ));
                    }
                }
            }
            return Ok((
                format!("master layout ({} window(s) in place)", pairs.len()),
                Vec::new(),
            ));
        }
        if !active_layout.is_empty() && active_layout != "dwindle" {
            return Err(format!(
                "it uses the {active_layout} layout; only dwindle, master, and scrolling are handled"
            ));
        }
        if ws.hasfullscreen {
            return Err("it has a fullscreen window".into());
        }
        if monitors.iter().any(|m| {
            let special = &m.special_workspace;
            workspace_matches(ws.id, &ws.name, special.id, &special.name)
        }) {
            return Err(
                "it is a special workspace on screen; only regular workspaces are rebuilt there"
                    .into(),
            );
        }
        // On the focused monitor's active workspace an un-floated window
        // goes next to the window under the pointer; anywhere else next to
        // the oldest node of the tree.
        let shown = monitors.iter().find(|m| {
            let active = &m.active_workspace;
            m.focused && workspace_matches(ws.id, &ws.name, active.id, &active.name)
        });
        if shown.is_some() && !on_screen {
            return Err(
                "it is the workspace on screen and --no-arrange-on-screen was given".into(),
            );
        }
        let live: Vec<&Client> = clients
            .iter()
            .filter(|c| c.mapped && !c.floating && on_workspace(ws.id, &ws.name, c))
            .collect();
        if live.iter().any(|c| !c.grouped.is_empty()) {
            return Err("it has grouped windows".into());
        }
        // Saved entries with a live tiled window here, as (entry, client).
        let pairs: Vec<(usize, &Client)> = saved
            .iter()
            .filter_map(|&i| {
                let (_, addr) = assigned.iter().find(|(e, _)| *e == i)?;
                live.iter().find(|c| &c.address == addr).map(|c| (i, *c))
            })
            .collect();
        if live.len() > pairs.len() {
            return Err(format!(
                "it has {} tiled window(s) that are not in the layout",
                live.len() - pairs.len()
            ));
        }
        if pairs.len() < 2 {
            return Ok((
                format!("{} tiled window(s), nothing to arrange", pairs.len()),
                Vec::new(),
            ));
        }

        let saved_rects: Vec<Rect> = saved
            .iter()
            .map(|&i| Rect::from_hypr(layout.windows[i].at, layout.windows[i].size))
            .collect();
        let tree = tiling::infer_tree(&saved_rects, cfg)
            .ok_or("the saved windows do not tile the workspace")?;
        let pos = |k: usize| pairs.iter().position(|(e, _)| *e == saved[k]);
        let tree = tree
            .prune(&|k| pos(k).is_some())
            .ok_or("no saved window is here")?;
        let tree = tree.map_leaves(&|k| pos(k).unwrap());
        let live_rects: Vec<(usize, Rect)> = pairs
            .iter()
            .enumerate()
            .map(|(i, (_, c))| (i, Rect::from_hypr(c.at, c.size)))
            .collect();
        let rects: Vec<Rect> = live_rects.iter().map(|(_, r)| *r).collect();
        let work = tiling::work_area(&rects, cfg).ok_or("no windows")?;
        let want = tiling::layout_rects(&tree, work, cfg);
        let off_target = |now: &[(usize, Rect)]| -> Vec<(String, String)> {
            tiling::matches(now, &want, TILE_TOLERANCE)
                .into_iter()
                .filter(|(_, ok)| !ok)
                .map(|(i, _)| {
                    let got = now.iter().find(|(w, _)| *w == i).map(|(_, r)| *r);
                    let goal = want.iter().find(|(w, _)| *w == i).map(|(_, r)| *r).unwrap();
                    (
                        label(&layout.windows[pairs[i].0]),
                        format!("at {} instead of {}", fmt_rect(got), fmt_rect(Some(goal))),
                    )
                })
                .collect()
        };
        if off_target(&live_rects).is_empty() {
            return Ok((
                format!("{} tiled windows already in place", pairs.len()),
                Vec::new(),
            ));
        }

        let cursor = hypr::cursor_pos().ok();
        let pointer = cursor.map(|c| (c.0 as f64 + 0.5, c.1 as f64 + 0.5));
        let (place, monitor) = match (shown, pointer) {
            (Some(m), Some(pointer)) => {
                let monitor = monitor_box(m);
                (
                    tiling::Placement::Visible { pointer, monitor },
                    Some(monitor),
                )
            }
            (Some(_), None) => {
                return Err("it is on screen and the pointer position is unknown".into())
            }
            (None, _) => (tiling::Placement::FirstNode, None),
        };
        let plan = match tiling::plan_rebuild(&tree, work, cfg, place, pointer) {
            Ok(p) => p,
            Err(_) if attempt < ARRANGE_ATTEMPTS => {
                // Only a plan that needs the pointer can fail; it may move
                // somewhere that works.
                thread::sleep(Duration::from_secs(1));
                continue;
            }
            Err(why) => return Err(format!("not rebuilt: {why}")),
        };
        let uses_pointer = shown.is_some()
            || plan.ops.iter().any(|o| {
                matches!(
                    o,
                    tiling::Op::Insert {
                        near_pointer: true,
                        ..
                    }
                )
            });
        let addrs: Vec<String> = pairs.iter().map(|(_, c)| c.address.clone()).collect();
        match hypr::run_tiling(
            &addrs,
            &plan.ops,
            if uses_pointer { cursor } else { None },
            monitor,
        ) {
            Ok(()) => {}
            Err(e) if format!("{e:#}").contains("pointer moved") && attempt < ARRANGE_ATTEMPTS => {
                continue
            }
            Err(e) => return Err(format!("rebuilding failed: {e:#}")),
        }
        let after = hypr::clients().map_err(err)?;
        let now: Vec<(usize, Rect)> = addrs
            .iter()
            .enumerate()
            .filter_map(|(i, a)| {
                after
                    .iter()
                    .find(|c| &c.address == a)
                    .map(|c| (i, Rect::from_hypr(c.at, c.size)))
            })
            .collect();
        let off = off_target(&now);
        let done = format!(
            "{} tiled windows rebuilt with {} operations{}, {} of them in place",
            pairs.len(),
            plan.ops.len(),
            if shown.is_some() {
                " on screen"
            } else if uses_pointer {
                " (using the pointer)"
            } else {
                ""
            },
            pairs.len() - off.len()
        );
        return Ok((done, off));
    }
    Err("the pointer kept moving".into())
}

/// Rebuild a single workspace's `dwindle` split tree and ratios from a
/// previously captured set of `(window_address, Rect)` pairs (used by
/// `encore watch` when a workspace returns to `dwindle` after visiting
/// `scrolling`, `master`, `monocle`, or floating workspace mode).
///
/// Windows opened while the workspace was in another layout are temporarily
/// floated while the saved tree is reconstructed, then unfloated so they append
/// cleanly onto the restored tree.
///
/// Returns `Ok(Some(summary))` when the tree was rebuilt, or `Ok(None)` when
/// already in place or nothing needed rebuilding.
pub fn restore_dwindle_tree(
    ws_id: i32,
    ws_name: &str,
    saved_entries: &[(String, Rect)],
) -> Result<Option<String>> {
    if saved_entries.len() < 2 {
        return Ok(None);
    }
    let cfg = hypr::dwindle_config()?;
    let workspaces = hypr::workspaces()?;
    let Some(ws) = workspaces
        .iter()
        .find(|ws| workspace_matches(ws_id, ws_name, ws.id, &ws.name))
    else {
        return Ok(None);
    };
    let active_layout = ws.tiled_layout.trim();
    if !active_layout.is_empty() && !active_layout.eq_ignore_ascii_case("dwindle") {
        return Ok(None);
    }
    if ws.hasfullscreen {
        return Ok(None);
    }
    let monitors = hypr::monitors()?;
    if monitors.iter().any(|m| {
        let special = &m.special_workspace;
        workspace_matches(ws.id, &ws.name, special.id, &special.name)
    }) {
        return Ok(None);
    }

    let clients = hypr::clients()?;
    let live_tiled: Vec<&Client> = clients
        .iter()
        .filter(|c| c.mapped && !c.hidden && !c.floating && on_workspace(ws.id, &ws.name, c))
        .collect();
    if live_tiled.len() < 2 || live_tiled.iter().any(|c| !c.grouped.is_empty()) {
        return Ok(None);
    }

    // Partition live tiled windows into those present in the saved dwindle tree
    // and any new windows opened while away in another layout mode.
    let mut known: Vec<(usize, &Client)> = Vec::new();
    let mut extras: Vec<String> = Vec::new();
    for c in &live_tiled {
        if let Some(idx) = saved_entries.iter().position(|(a, _)| a == &c.address) {
            known.push((idx, *c));
        } else {
            extras.push(c.address.clone());
        }
    }
    if known.len() < 2 {
        return Ok(None);
    }

    let saved_rects: Vec<Rect> = saved_entries.iter().map(|(_, r)| *r).collect();
    let Some(tree) = tiling::infer_tree(&saved_rects, &cfg) else {
        return Ok(None);
    };
    let pos = |k: usize| known.iter().position(|(idx, _)| *idx == k);
    let Some(tree) = tree.prune(&|k| pos(k).is_some()) else {
        return Ok(None);
    };
    let tree = tree.map_leaves(&|k| pos(k).unwrap());

    // If no extras exist and live rectangles already match the saved tree,
    // skip without touching any windows.
    if extras.is_empty() {
        let live_rects: Vec<(usize, Rect)> = known
            .iter()
            .enumerate()
            .map(|(i, (_, c))| (i, Rect::from_hypr(c.at, c.size)))
            .collect();
        let rects: Vec<Rect> = live_rects.iter().map(|(_, r)| *r).collect();
        if let Some(work) = tiling::work_area(&rects, &cfg) {
            let want = tiling::layout_rects(&tree, work, &cfg);
            if tiling::matches(&live_rects, &want, TILE_TOLERANCE)
                .iter()
                .all(|(_, ok)| *ok)
            {
                return Ok(None);
            }
        }
    }

    // Temporarily park newly opened windows so the saved tree rebuilds into
    // exact proportions, then unfloat them so they append cleanly.
    let mut parked_extras: Vec<String> = Vec::new();
    for addr in &extras {
        if hypr::set_window_floating(addr, true).is_ok() {
            parked_extras.push(addr.clone());
        }
    }

    let rebuild_res = (|| -> Result<String> {
        let clients_now = hypr::clients()?;
        let live_known: Vec<(usize, Rect)> = known
            .iter()
            .enumerate()
            .filter_map(|(i, (_, orig))| {
                clients_now
                    .iter()
                    .find(|c| c.address == orig.address)
                    .map(|c| (i, Rect::from_hypr(c.at, c.size)))
            })
            .collect();
        if live_known.len() != known.len() {
            anyhow::bail!("window closed during dwindle rebuild");
        }
        let rects: Vec<Rect> = live_known.iter().map(|(_, r)| *r).collect();
        let work = tiling::work_area(&rects, &cfg)
            .ok_or_else(|| anyhow::anyhow!("could not compute workspace work area"))?;

        let shown = monitors.iter().find(|m| {
            let active = &m.active_workspace;
            m.focused && workspace_matches(ws.id, &ws.name, active.id, &active.name)
        });
        let cursor = hypr::cursor_pos().ok();
        let pointer = cursor.map(|c| (c.0 as f64 + 0.5, c.1 as f64 + 0.5));
        let (place, monitor) = match (shown, pointer) {
            (Some(m), Some(pointer)) => {
                let monitor = monitor_box(m);
                (
                    tiling::Placement::Visible { pointer, monitor },
                    Some(monitor),
                )
            }
            (Some(_), None) => anyhow::bail!("pointer position unknown on visible workspace"),
            (None, _) => (tiling::Placement::FirstNode, None),
        };
        let plan = tiling::plan_rebuild(&tree, work, &cfg, place, pointer)
            .map_err(|why| anyhow::anyhow!("dwindle plan failed: {why}"))?;
        let uses_pointer = shown.is_some()
            || plan.ops.iter().any(|o| {
                matches!(
                    o,
                    tiling::Op::Insert {
                        near_pointer: true,
                        ..
                    }
                )
            });
        let addrs: Vec<String> = known.iter().map(|(_, c)| c.address.clone()).collect();
        hypr::run_tiling(
            &addrs,
            &plan.ops,
            if uses_pointer { cursor } else { None },
            monitor,
        )?;
        Ok(if parked_extras.is_empty() {
            format!("{} tiled windows rebuilt", known.len())
        } else {
            format!(
                "{} tiled windows rebuilt (+ {} new appended)",
                known.len(),
                parked_extras.len()
            )
        })
    })();

    for addr in &parked_extras {
        let _ = hypr::set_window_floating(addr, false);
    }

    match rebuild_res {
        Ok(summary) => Ok(Some(summary)),
        Err(e) => Err(e),
    }
}

/// A monitor's area in layout coordinates.
fn monitor_box(m: &hypr::Monitor) -> Rect {
    let scale = if m.scale > 0.0 { m.scale as f64 } else { 1.0 };
    let (w, h) = (m.width as f64 / scale, m.height as f64 / scale);
    let (w, h) = if m.transform % 2 == 1 { (h, w) } else { (w, h) };
    Rect::new(m.x as f64, m.y as f64, w, h)
}

fn fmt_rect(r: Option<Rect>) -> String {
    match r {
        Some(r) => format!("{:.0},{:.0} {:.0}x{:.0}", r.x, r.y, r.w, r.h),
        None => "nowhere".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hypr::WorkspaceRef;
    use crate::model::Launch;

    #[test]
    fn workspace_matching_handles_mixed_ids_symmetrically() {
        for (left, right, name, expected) in [
            (3, 0, "3", true),
            (-98, 0, "special:chat", true),
            (-98, -97, "special:chat", true),
            (-1337, -1338, "chat", true),
            (3, 4, "chat", false),
            (0, 0, "", false),
            (0, 3, "", false),
        ] {
            for (a, b) in [(left, right), (right, left)] {
                let w = entry("foot", "", a, name);
                let c = client("0x1", "foot", "", b, name);
                assert_eq!(on_workspace(a, name, &c), expected, "{a}, {b}, {name}");
                assert_eq!(same_workspace(&w, b, name), expected, "{a}, {b}, {name}");
            }
        }
    }

    #[test]
    fn active_workspace_selector_preserves_special_names() {
        for (id, name, expected) in [
            (Some(0), Some("special"), Some("special")),
            (Some(0), Some("special:special"), Some("special:special")),
            (Some(-98), Some("scratch"), Some("special:scratch")),
            (Some(-1337), Some("special"), Some("name:special")),
            (Some(5), None, Some("5")),
            (Some(-98), None, None),
            (Some(0), Some(""), None),
            (None, Some("special"), None),
        ] {
            assert_eq!(active_workspace_selector(id, name).as_deref(), expected);
        }
    }

    #[test]
    fn idless_special_workspaces_restore_and_match_by_name() {
        let w = entry("foot", "", 0, "special:scratchpad");
        let other = client("0x1", "foot", "", 0, "special:minimized");
        assert_eq!(workspace_selector(&w).unwrap(), "special:scratchpad");
        assert!(is_special(&w));
        assert!(!on_workspace(0, &w.workspace_name, &other));
        assert!(!same_workspace(&w, 0, &other.workspace.name));
        assert!(same_workspace(&w, -98, "special:scratchpad"));
        assert_eq!(workspace_selector(&entry("foot", "", 0, "chat")).unwrap(), "name:chat");
    }

    fn entry(class: &str, title: &str, ws: i32, ws_name: &str) -> WindowEntry {
        WindowEntry {
            class: class.into(),
            initial_class: class.into(),
            title: title.into(),
            workspace_id: ws,
            workspace_name: ws_name.into(),
            monitor: "DP-1".into(),
            floating: false,
            pinned: false,
            fullscreen: 0,
            at: [0, 0],
            size: [100, 100],
            pid: 1,
            launch: Launch {
                argv: vec![class.to_lowercase()],
                ..Default::default()
            },
            secondary: false,
            disabled: false,
            tiled_layout: None,
            group: None,
            group_index: None,
            window_order: None,
        }
    }

    fn client(addr: &str, class: &str, title: &str, ws: i32, ws_name: &str) -> Client {
        Client {
            address: addr.into(),
            mapped: true,
            class: class.into(),
            initial_class: class.into(),
            title: title.into(),
            workspace: WorkspaceRef {
                id: ws,
                name: ws_name.into(),
            },
            ..Default::default()
        }
    }

    fn mon(name: &str, x: i32, y: i32) -> MonitorInfo {
        MonitorInfo {
            id: 0,
            name: name.into(),
            width: 1920,
            height: 1080,
            x,
            y,
            scale: 1.0,
            transform: 0,
            active_workspace_id: None,
            active_workspace_name: None,
            focused: false,
        }
    }

    #[test]
    fn correspond_does_not_steal_exact_title() {
        let pending = vec![
            Pending {
                entry: 0,
                label: "Docs".into(),
                class: "firefox".into(),
                initial_class: "firefox".into(),
                title: "Docs".into(),
                workspace_id: 2,
                workspace_name: "2".into(),
                selector: "2".into(),
                window_order: None,
            },
            Pending {
                entry: 1,
                label: "Mail".into(),
                class: "firefox".into(),
                initial_class: "firefox".into(),
                title: "Mail".into(),
                workspace_id: 3,
                workspace_name: "3".into(),
                selector: "3".into(),
                window_order: None,
            },
        ];
        // Fresh window 0 has a changed title ("NewTab"); fresh window 1 matches
        // "Docs" exactly. "NewTab" must not steal pending[0] ("Docs").
        let now = vec![
            client("0x1", "firefox", "NewTab", 1, "1"),
            client("0x2", "firefox", "Docs", 1, "1"),
        ];
        let got = correspond(&pending, &[], &now);
        assert!(got.contains(&Placement::Move {
            pending: 0,
            address: "0x2".into(),
            workspace: "2".into(),
        }));
        assert!(got.contains(&Placement::Move {
            pending: 1,
            address: "0x1".into(),
            workspace: "3".into(),
        }));
    }

    fn rules(w: &WindowEntry) -> String {
        rules_for(w, &[mon("DP-1", 0, 0)], None).unwrap()
    }

    #[test]
    fn web_apps_launch_after_everything_else() {
        let mut app = entry("chrome-x.com__-Default", "X", 2, "2");
        app.launch.browser = Some(BrowserWindow::WebApp {
            url: "https://x.com/".into(),
            url_source: crate::browser::UrlSource::Process,
            profile: None,
        });
        let mut normal = entry("chromium", "tab", 3, "3");
        normal.launch.browser = Some(BrowserWindow::Normal);
        let term = entry("kitty", "t", 4, "4");
        let mut order = [&app, &normal, &term];
        order.sort_by_key(|w| launches_late(w));
        let classes: Vec<&str> = order.iter().map(|w| w.class.as_str()).collect();
        assert_eq!(classes, ["chromium", "kitty", "chrome-x.com__-Default"]);
    }

    // ---- hand-off ----------------------------------------------------------

    fn browser_entry(class: &str, pid: i32, app: Option<&str>) -> WindowEntry {
        let mut w = entry(class, "", 2, "2");
        w.pid = pid;
        w.launch.argv = vec!["/usr/lib/chromium/chromium".into()];
        w.launch.browser = Some(match app {
            Some(url) => BrowserWindow::WebApp {
                url: url.into(),
                url_source: crate::browser::UrlSource::Process,
                profile: None,
            },
            None => BrowserWindow::Normal,
        });
        w
    }

    #[test]
    fn handoff_follows_the_first_launched_window_of_the_process() {
        let normal = browser_entry("chromium", 7, None);
        let x = browser_entry("chrome-x.com__-Default", 7, Some("https://x.com/"));
        let maps = browser_entry(
            "chrome-maps.google.com__-Default",
            7,
            Some("https://maps.google.com/"),
        );
        let other = browser_entry("chromium", 8, None);
        let term = entry("kitty", "", 1, "1");
        let mut unknown = entry("foo", "", 1, "1");
        unknown.pid = 0;
        let mut unknown2 = unknown.clone();
        unknown2.class = "bar".into();
        let order = [&normal, &term, &other, &unknown, &x, &unknown2, &maps];
        let all = [true; 7];
        let leaders: Vec<Option<usize>> = (0..order.len())
            .map(|k| handoff_leader(&order, &all, k))
            .collect();
        assert_eq!(
            leaders,
            vec![None, None, None, None, Some(0), None, Some(0)]
        );
        // The normal window failed to launch: the first web app starts the
        // browser and the second one waits for it.
        let mut launched = all;
        launched[0] = false;
        assert_eq!(handoff_leader(&order, &launched, 4), None);
        assert_eq!(handoff_leader(&order, &launched, 6), Some(4));
    }

    fn nautilus(pid: i32, ws: i32, secondary: bool, cmd: bool) -> WindowEntry {
        let mut w = entry("org.gnome.Nautilus", "", ws, &ws.to_string());
        w.pid = pid;
        w.launch.argv = vec!["nautilus".into(), "--new-window".into()];
        w.secondary = secondary;
        if cmd {
            w.launch.new_window = Some(crate::model::NewWindow {
                argv: vec!["nautilus".into(), "--new-window".into()],
            });
        }
        w
    }

    #[test]
    fn secondary_windows_launch_with_a_new_window_command_or_an_override() {
        let first = nautilus(5, 1, false, false);
        let known = nautilus(5, 2, true, true);
        let unknown = nautilus(5, 3, true, false);
        assert_eq!(skip_reason(&first), None);
        assert_eq!(skip_reason(&known), None);
        assert_eq!(
            skip_reason(&unknown),
            Some("shares a process with an earlier window")
        );
        let mut custom = unknown.clone();
        custom.launch.command = Some("nautilus -w /tmp".into());
        assert_eq!(skip_reason(&custom), None);
        let mut off = known.clone();
        off.disabled = true;
        assert_eq!(skip_reason(&off), Some("disabled"));
        // Restore and the watcher agree on what comes back.
        for w in [&first, &known, &unknown, &custom, &off] {
            assert_eq!(skip_reason(w).is_none(), crate::watch::launchable(w));
        }
    }

    /// One window of every kind, with the method it should get.
    fn method_cases() -> Vec<(&'static str, WindowEntry, Method)> {
        use crate::desktop::{DesktopKind, DesktopLaunch};
        use crate::model::{ForegroundProcess, TerminalHint};
        use crate::terminal::TerminalKind;
        let steam = DesktopLaunch {
            kind: DesktopKind::SteamGame,
            id: None,
            file: None,
            argv: vec!["steam".into(), "steam://rungameid/570".into()],
            cwd: None,
            terminal: false,
            relaunch: true,
        };
        let term = |relaunch_foreground: bool, foreground: bool| {
            let mut w = entry("Alacritty", "", 1, "1");
            w.launch.argv = vec!["alacritty".into()];
            w.launch.terminal = Some(TerminalHint {
                kind: TerminalKind::Alacritty,
                shell_cwd: Some("/home/u".into()),
                shell: Some("bash".into()),
                foreground: foreground.then(|| ForegroundProcess {
                    name: "nvim".into(),
                    argv: vec!["nvim".into()],
                    cwd: None,
                }),
                relaunch_foreground,
                multiplexer: None,
            });
            w
        };
        let with = |mut w: WindowEntry, f: &dyn Fn(&mut WindowEntry)| {
            f(&mut w);
            w
        };
        let normal = browser_entry("chromium", 7, None);
        let unknown = nautilus(5, 3, true, false);
        vec![
            ("plain", entry("kitty", "", 1, "1"), Method::Replay),
            (
                "no argv",
                with(entry("foo", "", 1, "1"), &|w| w.launch.argv.clear()),
                Method::NoCommand,
            ),
            (
                "disabled wins over everything",
                with(normal.clone(), &|w| {
                    w.disabled = true;
                    w.launch.command = Some("x".into());
                }),
                Method::Disabled,
            ),
            (
                "override",
                with(entry("kitty", "", 1, "1"), &|w| {
                    w.launch.command = Some("foot".into())
                }),
                Method::Override,
            ),
            (
                "override on a window with no argv",
                with(entry("foo", "", 1, "1"), &|w| {
                    w.launch.argv.clear();
                    w.launch.command = Some("foo".into());
                }),
                Method::Override,
            ),
            (
                "override wins over the desktop entry",
                with(entry("steam_app_570", "", 1, "1"), &|w| {
                    w.launch.desktop = Some(steam.clone());
                    w.launch.command = Some("gamescope -- steam".into());
                }),
                Method::Override,
            ),
            (
                "desktop entry",
                with(entry("steam_app_570", "", 1, "1"), &|w| {
                    w.launch.desktop = Some(steam.clone())
                }),
                Method::DesktopEntry,
            ),
            (
                "desktop entry recorded for the UI only",
                with(entry("steam_app_570", "", 1, "1"), &|w| {
                    let mut d = steam.clone();
                    d.relaunch = false;
                    w.launch.desktop = Some(d);
                }),
                Method::Replay,
            ),
            (
                "desktop entry with no command",
                with(entry("steam_app_570", "", 1, "1"), &|w| {
                    let mut d = steam.clone();
                    d.argv.clear();
                    w.launch.desktop = Some(d);
                }),
                Method::Replay,
            ),
            (
                "first window of an app",
                nautilus(5, 1, false, false),
                Method::Replay,
            ),
            (
                "new-window command",
                nautilus(5, 2, true, true),
                Method::NewWindow,
            ),
            (
                "later window, no command",
                unknown.clone(),
                Method::SharedProcess,
            ),
            (
                "later window with an override",
                with(unknown, &|w| {
                    w.launch.command = Some("nautilus -w /tmp".into())
                }),
                Method::Override,
            ),
            ("browser", normal.clone(), Method::Browser),
            (
                "second browser window",
                with(normal, &|w| w.secondary = true),
                Method::BrowserSession,
            ),
            (
                "web app",
                browser_entry("chrome-x.com__-Default", 7, Some("https://x.com/")),
                Method::WebApp,
            ),
            (
                "terminal",
                term(false, true),
                Method::Terminal { foreground: false },
            ),
            (
                "terminal rerunning its program",
                term(true, true),
                Method::Terminal { foreground: true },
            ),
            (
                "terminal allowed to rerun, nothing was running",
                term(true, false),
                Method::Terminal { foreground: false },
            ),
        ]
    }

    #[test]
    fn method_names_how_each_window_comes_back() {
        for (what, w, want) in method_cases() {
            assert_eq!(method(&w), want, "{what}");
        }
    }

    #[test]
    fn method_agrees_with_what_restore_and_the_watcher_do() {
        for (what, w, m) in method_cases() {
            // The rule restore skipped by before `method` existed.
            let skip = if w.disabled {
                Some("disabled")
            } else if !crate::new_window::relaunched(&w) {
                Some("shares a process with an earlier window")
            } else if w.shell_command().is_none() {
                Some("no launch command recorded")
            } else {
                None
            };
            assert_eq!(skip_reason(&w), skip, "{what}");
            assert_eq!(m.launched(), skip.is_none(), "{what}");
            assert_eq!(m.launched(), crate::watch::launchable(&w), "{what}");
            if m.launched() {
                assert!(w.shell_command().is_some(), "{what}");
            }
            assert!(!m.describe().is_empty());
        }
    }

    #[test]
    fn method_matches_the_command_that_runs() {
        for (what, w, m) in method_cases() {
            let cmd = w.shell_command().unwrap_or_default();
            match m {
                Method::Override => assert_eq!(Some(&cmd), w.launch.command.as_ref(), "{what}"),
                Method::DesktopEntry => assert_eq!(cmd, "steam steam://rungameid/570", "{what}"),
                Method::NewWindow => assert!(cmd.ends_with("nautilus --new-window"), "{what}"),
                Method::Terminal { foreground } => {
                    assert_eq!(cmd.contains("nvim"), foreground, "{what}")
                }
                Method::WebApp => assert!(cmd.contains("--app="), "{what}"),
                Method::Browser => assert!(!cmd.contains("--app"), "{what}"),
                _ => {}
            }
        }
    }

    #[test]
    fn secondary_windows_follow_the_first_window_of_their_process() {
        // Sorted by position, a second window may come before the first.
        let second = nautilus(5, 1, true, true);
        let first = nautilus(5, 2, false, false);
        let third = nautilus(5, 3, true, true);
        let other = entry("kitty", "", 4, "4");
        let mut order = vec![&second, &first, &other, &third];
        order.sort_by_key(|w| launches_late(w));
        assert!(std::ptr::eq(order[0], &first) && std::ptr::eq(order[1], &other));
        assert!(std::ptr::eq(order[2], &second) && std::ptr::eq(order[3], &third));
        let all = [true; 4];
        let leaders: Vec<Option<usize>> = (0..order.len())
            .map(|k| handoff_leader(&order, &all, k))
            .collect();
        assert_eq!(leaders, vec![None, None, Some(0), Some(0)]);
        // The first window was not launched (disabled, `--missing` found it
        // running, or it failed): the second goes to whatever runs.
        let mut launched = all;
        launched[0] = false;
        assert_eq!(handoff_leader(&order, &launched, 2), None);
    }

    #[test]
    fn a_running_program_means_a_handed_off_launch() {
        let mut w = entry("org.gnome.Nautilus", "", 4, "4");
        w.launch.argv = vec!["/usr/bin/nautilus".into(), "--gapplication-service".into()];
        let live = ["/usr/lib/chromium/chromium", "/usr/bin/nautilus"];
        assert!(program_running(&w, live));
        assert!(!program_running(&w, ["/usr/bin/bash"]));
        assert!(program_running(&w, ["/usr/bin/nautilus (deleted)"]));
        // A bare recorded name is compared by file name.
        w.launch.argv = vec!["nautilus".into()];
        assert!(program_running(&w, live));
        // Not with an override, for a terminal, or with nothing recorded.
        w.launch.command = Some("nautilus -w".into());
        assert!(!program_running(&w, live));
        w.launch.command = None;
        w.launch.argv.clear();
        assert!(!program_running(&w, live));
        let mut t = entry("Alacritty", "", 1, "1");
        t.launch.argv = vec!["alacritty".into()];
        t.launch.terminal = Some(crate::model::TerminalHint {
            kind: crate::terminal::TerminalKind::Alacritty,
            shell_cwd: None,
            shell: None,
            foreground: None,
            relaunch_foreground: false,
            multiplexer: None,
        });
        assert!(!program_running(&t, ["/usr/bin/alacritty"]));
    }

    #[test]
    fn new_window_by_class_then_executable() {
        let mut known: HashSet<String> = ["0x1".to_string()].into();
        let mut a = client("0x1", "chromium", "", 3, "3");
        a.pid = 10;
        let mut b = client("0x2", "chromium-browser", "", 3, "3");
        b.pid = 11;
        let mut c = client("0x3", "kitty", "", 3, "3");
        c.pid = 12;
        let now = [a, b, c];
        let exe_of = |pid: i32| match pid {
            10 | 11 => Some("/usr/lib/chromium/chromium".to_string()),
            12 => Some("/usr/bin/kitty (deleted)".to_string()),
            _ => None,
        };
        let by_class = Expect {
            class: "chromium",
            initial_class: "chromium",
            exe: None,
        };
        // 0x1 is not new; nothing else has the class.
        assert_eq!(find_new_window(&by_class, &known, &now, &exe_of), None);
        let by_exe = Expect {
            exe: Some("/usr/lib/chromium/chromium"),
            ..by_class
        };
        assert_eq!(
            find_new_window(&by_exe, &known, &now, &exe_of).as_deref(),
            Some("0x2")
        );
        // A bare argv[0] matches the file name of the executable.
        let kitty = Expect {
            class: "other",
            initial_class: "",
            exe: Some("kitty"),
        };
        assert_eq!(
            find_new_window(&kitty, &known, &now, &exe_of).as_deref(),
            Some("0x3")
        );
        known.insert("0x2".into());
        assert_eq!(find_new_window(&by_exe, &known, &now, &exe_of), None);
        // Unmapped windows and windows without a class yet do not count.
        let mut d = client("0x4", "chromium", "", 3, "3");
        d.mapped = false;
        let e = client("0x5", "", "", 3, "3");
        assert_eq!(find_new_window(&by_class, &known, &[d, e], &exe_of), None);
    }

    #[test]
    fn expect_uses_executable_only_for_the_process_leader() {
        let w = browser_entry("chromium", 7, None);
        assert_eq!(Expect::of(&w, true).exe, Some("/usr/lib/chromium/chromium"));
        assert_eq!(Expect::of(&w, false).exe, None);
        let mut custom = w.clone();
        custom.launch.command = Some("my-browser".into());
        assert_eq!(Expect::of(&custom, true).exe, None);
    }

    // ---- rules_for -------------------------------------------------------

    #[test]
    fn rules_tiled() {
        let w = entry("kitty", "t", 3, "3");
        assert_eq!(rules(&w), "workspace 3 silent; monitor DP-1 silent");
    }

    #[test]
    fn rules_no_monitor_recorded() {
        let mut w = entry("kitty", "t", 3, "3");
        w.monitor.clear();
        assert_eq!(rules(&w), "workspace 3 silent");
    }

    #[test]
    fn rules_floating_monitor_at_origin() {
        let mut w = entry("pavucontrol", "", 2, "2");
        w.floating = true;
        w.at = [100, 200];
        w.size = [640, 480];
        assert_eq!(
            rules(&w),
            "workspace 2 silent; monitor DP-1 silent; float; size 640 480; move 100 200"
        );
    }

    #[test]
    fn rules_floating_is_monitor_local() {
        let mut w = entry("pavucontrol", "", 2, "2");
        w.monitor = "HDMI-A-1".into();
        w.floating = true;
        w.at = [2660, 250];
        w.size = [640, 480];
        let saved = [mon("DP-1", 0, 0), mon("HDMI-A-1", 2560, 200)];
        let connected = vec!["DP-1".to_string(), "HDMI-A-1".to_string()];
        assert_eq!(
            rules_for(&w, &saved, Some(&connected)).unwrap(),
            "workspace 2 silent; monitor HDMI-A-1 silent; float; size 640 480; move 100 50"
        );
    }

    #[test]
    fn rules_negative_monitor_offset() {
        let mut w = entry("x", "", 1, "1");
        w.monitor = "DP-2".into();
        w.floating = true;
        w.at = [-1900, 10];
        let saved = [mon("DP-2", -1920, 0)];
        assert_eq!(
            rules_for(&w, &saved, None).unwrap(),
            "workspace 1 silent; monitor DP-2 silent; float; size 100 100; move 20 10"
        );
    }

    #[test]
    fn rules_monitor_disconnected() {
        let mut w = entry("pavucontrol", "", 2, "2");
        w.monitor = "HDMI-A-1".into();
        w.floating = true;
        w.at = [2660, 250];
        let saved = [mon("DP-1", 0, 0), mon("HDMI-A-1", 2560, 200)];
        let connected = vec!["DP-1".to_string()];
        assert_eq!(
            rules_for(&w, &saved, Some(&connected)).unwrap(),
            "workspace 2 silent; float; size 100 100; center"
        );
        // Tiled windows just lose the monitor rule.
        w.floating = false;
        assert_eq!(
            rules_for(&w, &saved, Some(&connected)).unwrap(),
            "workspace 2 silent"
        );
    }

    #[test]
    fn rules_floating_monitor_not_in_layout() {
        let mut w = entry("x", "", 2, "2");
        w.monitor = "DP-9".into();
        w.floating = true;
        assert_eq!(
            rules_for(&w, &[mon("DP-1", 0, 0)], None).unwrap(),
            "workspace 2 silent; monitor DP-9 silent; float; size 100 100; center"
        );
    }

    #[test]
    fn rules_pinned() {
        let mut w = entry("mpv", "", 1, "1");
        w.floating = true;
        w.pinned = true;
        assert_eq!(
            rules(&w),
            "workspace 1 silent; monitor DP-1 silent; float; size 100 100; move 0 0; pin"
        );
    }

    #[test]
    fn rules_fullscreen_states() {
        let mut w = entry("mpv", "", 1, "1");
        let base = "workspace 1 silent; monitor DP-1 silent";
        w.fullscreen = 0;
        assert_eq!(rules(&w), base);
        w.fullscreen = 1;
        assert_eq!(rules(&w), format!("{base}; maximize"));
        w.fullscreen = 2;
        assert_eq!(rules(&w), format!("{base}; fullscreen"));
        w.fullscreen = 3;
        assert_eq!(rules(&w), format!("{base}; fullscreen"));
        w.fullscreen = -1;
        assert_eq!(rules(&w), base);
    }

    #[test]
    fn rules_special_workspace() {
        let w = entry("kitty", "", -98, "special:magic");
        assert_eq!(
            rules(&w),
            "workspace special:magic silent; monitor DP-1 silent"
        );
        let w = entry("kitty", "", -99, "special:special");
        assert_eq!(
            rules(&w),
            "workspace special:special silent; monitor DP-1 silent"
        );
        let w = entry("kitty", "", -99, "");
        assert_eq!(rules(&w), "workspace special silent; monitor DP-1 silent");
    }

    #[test]
    fn rules_named_workspace() {
        let w = entry("kitty", "", -1337, "chat");
        assert_eq!(rules(&w), "workspace name:chat silent; monitor DP-1 silent");
        let w = entry("kitty", "", -1338, "my notes");
        assert_eq!(
            rules(&w),
            "workspace name:my notes silent; monitor DP-1 silent"
        );
        // A name that merely starts with "special" is still a named workspace;
        // without the `name:` prefix Hyprland would read it as special.
        let w = entry("kitty", "", -1339, "specialist");
        assert_eq!(
            rules(&w),
            "workspace name:specialist silent; monitor DP-1 silent"
        );
    }

    #[test]
    fn rules_unrepresentable() {
        assert!(rules_for(&entry("k", "", -1337, "a;b"), &[], None).is_err());
        assert!(rules_for(&entry("k", "", -1337, "a]b"), &[], None).is_err());
        assert!(rules_for(&entry("k", "", -1337, ""), &[], None).is_err());
    }

    // ---- temporary hand-off rule -----------------------------------------

    fn handoff(w: &WindowEntry) -> (String, Vec<&'static str>) {
        let effects = effects_for(w, &[mon("DP-1", 0, 0)], None).unwrap();
        let (fields, left_out) = handoff_rule_fields(&effects);
        let pattern = handoff_rule_pattern(w).unwrap();
        (
            hypr::window_rule_lua(
                &handoff_rule_name(3, &fields),
                "initial_class",
                &pattern,
                &fields,
            ),
            left_out,
        )
    }

    #[test]
    fn handoff_rule_tiled() {
        let w = entry("chrome-x.com__-Default", "X", 2, "2");
        let (lua, left_out) = handoff(&w);
        assert_eq!(
            lua,
            r#"hl.window_rule({ name = "encore-handoff-3-workspace", enabled = true, match = { initial_class = "^chrome\\-x\\.com__\\-Default$" }, workspace = "2 silent" })"#
        );
        assert_eq!(left_out, ["monitor"]);
    }

    #[test]
    fn handoff_rule_floating_carries_the_exec_rules() {
        let mut w = entry("pavucontrol", "", 2, "2");
        w.floating = true;
        w.at = [100, 200];
        w.size = [640, 480];
        w.fullscreen = 1;
        let (lua, left_out) = handoff(&w);
        assert_eq!(
            rules(&w),
            "workspace 2 silent; monitor DP-1 silent; float; size 640 480; move 100 200; maximize"
        );
        assert_eq!(
            lua,
            r#"hl.window_rule({ name = "encore-handoff-3-workspace-float-size-move-maximize", enabled = true, match = { initial_class = "^pavucontrol$" }, workspace = "2 silent", float = true, size = "640 480", move = "100 200", maximize = true })"#
        );
        assert_eq!(left_out, ["monitor"]);

        w.monitor = "gone".into();
        w.pinned = true;
        w.fullscreen = 2;
        let (lua, left_out) = handoff(&w);
        assert!(lua.starts_with(
            r#"hl.window_rule({ name = "encore-handoff-3-workspace-float-size-center-fullscreen","#
        ));
        assert!(
            lua.ends_with(r#"float = true, size = "640 480", center = true, fullscreen = true })"#)
        );
        assert_eq!(left_out, ["monitor", "pin"]);
    }

    #[test]
    fn handoff_rule_special_and_named_workspaces() {
        let (lua, _) = handoff(&entry("kitty", "", -98, "special:magic"));
        assert!(lua.contains(r#"workspace = "special:magic silent""#));
        let (lua, _) = handoff(&entry("kitty", "", -1338, "my notes"));
        assert!(lua.contains(r#"workspace = "name:my notes silent""#));
    }

    #[test]
    fn handoff_rule_matches_the_initial_class() {
        let mut w = entry("renamed", "", 1, "1");
        w.initial_class = "app.one".into();
        assert_eq!(handoff_rule_pattern(&w).as_deref(), Some(r"^app\.one$"));
        w.initial_class.clear();
        assert_eq!(handoff_rule_pattern(&w).as_deref(), Some("^renamed$"));
        w.class.clear();
        assert_eq!(handoff_rule_pattern(&w), None);
    }

    #[test]
    fn handoff_rule_names_are_bounded() {
        // Every combination of the saved state that changes the rule's
        // fields gives one of nine names per slot.
        let mut names = HashSet::new();
        for floating in [false, true] {
            for monitor in ["DP-1", "gone", ""] {
                for pinned in [false, true] {
                    for fullscreen in [0, 1, 2, 3] {
                        for ws in [(2, "2"), (-98, "special:magic"), (-1337, "chat")] {
                            let mut w = entry("x", "", ws.0, ws.1);
                            w.floating = floating;
                            w.monitor = monitor.into();
                            w.pinned = pinned;
                            w.fullscreen = fullscreen;
                            let effects = effects_for(&w, &[mon("DP-1", 0, 0)], None).unwrap();
                            let (fields, _) = handoff_rule_fields(&effects);
                            names.insert(handoff_rule_name(0, &fields));
                        }
                    }
                }
            }
        }
        assert_eq!(names.len(), 9, "{names:?}");
    }

    #[test]
    fn handoff_rule_preview_names_what_is_left_out() {
        let mut w = entry("mpv", "", 1, "1");
        w.floating = true;
        w.pinned = true;
        let effects = effects_for(&w, &[mon("DP-1", 0, 0)], None).unwrap();
        let p = handoff_rule_preview(&w, &effects);
        assert!(p.starts_with("until its window appears (at most 30 s): hl.window_rule({ name = \"encore-handoff-0-workspace-float-size-move\""));
        assert!(p.ends_with(" (not carried: monitor, pin)"));
        let mut nameless = w.clone();
        nameless.class.clear();
        nameless.initial_class.clear();
        assert!(handoff_rule_preview(&nameless, &effects).contains("no class recorded"));
    }

    // ---- match_present ---------------------------------------------------

    fn present(entries: &[WindowEntry], live: &[Client]) -> Vec<Option<usize>> {
        let refs: Vec<&WindowEntry> = entries.iter().collect();
        match_present(&refs, live)
    }

    #[test]
    fn missing_nothing_running() {
        let e = [entry("kitty", "a", 1, "1")];
        assert_eq!(present(&e, &[]), vec![None]);
    }

    #[test]
    fn missing_counts_as_multiset() {
        let e = [
            entry("kitty", "a", 1, "1"),
            entry("kitty", "b", 2, "2"),
            entry("kitty", "c", 3, "3"),
        ];
        let live = [
            client("0x1", "kitty", "zzz", 7, "7"),
            client("0x2", "kitty", "yyy", 8, "8"),
        ];
        let r = present(&e, &live);
        assert_eq!(r.iter().filter(|m| m.is_some()).count(), 2);
        assert_eq!(r, vec![Some(0), Some(1), None]);
    }

    #[test]
    fn missing_more_live_than_saved() {
        let e = [entry("kitty", "a", 1, "1")];
        let live = [
            client("0x1", "kitty", "x", 1, "1"),
            client("0x2", "kitty", "y", 1, "1"),
        ];
        assert_eq!(present(&e, &live), vec![Some(0)]);
    }

    #[test]
    fn missing_prefers_title_then_workspace() {
        let e = [
            entry("Alacritty", "htop", 1, "1"),
            entry("Alacritty", "carlos@host:~", 1, "1"),
            entry("Alacritty", "vim", 3, "3"),
        ];
        // One live terminal with the second entry's title, one on ws 3.
        let live = [
            client("0x1", "Alacritty", "something", 3, "3"),
            client("0x2", "Alacritty", "carlos@host:~", 4, "4"),
        ];
        // Title match pairs entry 1 with 0x2; workspace match pairs entry 2
        // with 0x1; entry 0 is the one launched.
        assert_eq!(present(&e, &live), vec![None, Some(1), Some(0)]);
    }

    #[test]
    fn missing_title_does_not_block_class_match() {
        let e = [entry("Alacritty", "old title", 1, "1")];
        let live = [client("0x1", "Alacritty", "new title", 5, "5")];
        assert_eq!(present(&e, &live), vec![Some(0)]);
    }

    #[test]
    fn missing_classes_are_separate() {
        let e = [entry("kitty", "", 1, "1"), entry("firefox", "", 1, "1")];
        let live = [client("0x1", "firefox", "", 1, "1")];
        assert_eq!(present(&e, &live), vec![None, Some(0)]);
    }

    #[test]
    fn missing_matches_initial_class() {
        let mut e = entry("renamed", "", 1, "1");
        e.initial_class = "app".into();
        let mut c = client("0x1", "other", "", 1, "1");
        c.initial_class = "app".into();
        assert_eq!(present(&[e], &[c]), vec![Some(0)]);
    }

    #[test]
    fn missing_ignores_unmapped() {
        let e = [entry("kitty", "", 1, "1")];
        let mut c = client("0x1", "kitty", "", 1, "1");
        c.mapped = false;
        assert_eq!(present(&e, &[c]), vec![None]);
    }

    #[test]
    fn missing_special_workspace_by_name() {
        let e = [
            entry("kitty", "", -97, "special:term"),
            entry("kitty", "", -98, "special:magic"),
        ];
        let live = [client("0x1", "kitty", "", -98, "special:magic")];
        assert_eq!(present(&e, &live), vec![None, Some(0)]);
    }

    // ---- correspond ------------------------------------------------------

    fn pend(class: &str, title: &str, ws: i32, ws_name: &str) -> Pending {
        let e = entry(class, title, ws, ws_name);
        Pending {
            entry: 0,
            label: label(&e),
            class: e.class.clone(),
            initial_class: e.initial_class.clone(),
            title: e.title.clone(),
            workspace_id: ws,
            workspace_name: ws_name.into(),
            selector: workspace_selector(&e).unwrap(),
            window_order: None,
        }
    }

    #[test]
    fn fixup_rules_applied() {
        let p = [pend("kitty", "", 3, "3")];
        let now = [client("0xa", "kitty", "", 3, "3")];
        assert_eq!(
            correspond(&p, &[], &now),
            vec![Placement::InPlace {
                pending: 0,
                address: "0xa".into()
            }]
        );
    }

    #[test]
    fn fixup_stray_is_moved() {
        let p = [pend("chrome-x.com__-Default", "", 2, "2")];
        let before = [client("0x1", "chromium", "", 3, "3")];
        let now = [
            client("0x1", "chromium", "", 3, "3"),
            client("0xb", "chrome-x.com__-Default", "", 1, "1"),
        ];
        assert_eq!(
            correspond(&p, &before, &now),
            vec![Placement::Move {
                pending: 0,
                address: "0xb".into(),
                workspace: "2".into()
            }]
        );
    }

    #[test]
    fn fixup_ignores_old_and_unrelated_windows() {
        let p = [pend("kitty", "", 3, "3")];
        let before = [client("0x1", "kitty", "", 1, "1")];
        let now = [
            client("0x1", "kitty", "", 1, "1"),
            client("0x2", "firefox", "", 1, "1"),
        ];
        assert!(correspond(&p, &before, &now).is_empty());
    }

    #[test]
    fn fixup_waits_for_class() {
        let p = [pend("kitty", "", 3, "3")];
        let now = [client("0x2", "", "", 1, "1")];
        assert!(correspond(&p, &[], &now).is_empty());
    }

    #[test]
    fn fixup_placed_window_claims_its_entry_first() {
        // Two terminals; one landed right on ws 4, the other on ws 1.
        // Even though the stray comes first in the list, it must take the ws 2
        // entry and leave the ws 4 entry to the placed window.
        let p = [pend("foot", "", 4, "4"), pend("foot", "", 2, "2")];
        let now = [
            client("0xs", "foot", "", 1, "1"),
            client("0xp", "foot", "", 4, "4"),
        ];
        let r = correspond(&p, &[], &now);
        assert_eq!(
            r,
            vec![
                Placement::InPlace {
                    pending: 0,
                    address: "0xp".into()
                },
                Placement::Move {
                    pending: 1,
                    address: "0xs".into(),
                    workspace: "2".into()
                },
            ]
        );
    }

    #[test]
    fn fixup_prefers_title() {
        let p = [
            pend("chromium", "Mail", 2, "2"),
            pend("chromium", "Docs", 5, "5"),
        ];
        let now = [client("0xd", "chromium", "Docs", 1, "1")];
        assert_eq!(
            correspond(&p, &[], &now),
            vec![Placement::Move {
                pending: 1,
                address: "0xd".into(),
                workspace: "5".into()
            }]
        );
    }

    #[test]
    fn fixup_more_windows_than_pending() {
        let p = [pend("kitty", "", 3, "3")];
        let now = [
            client("0x1", "kitty", "", 1, "1"),
            client("0x2", "kitty", "", 1, "1"),
        ];
        let r = correspond(&p, &[], &now);
        assert_eq!(r.len(), 1);
        assert_eq!(
            r[0],
            Placement::Move {
                pending: 0,
                address: "0x1".into(),
                workspace: "3".into()
            }
        );
    }

    #[test]
    fn fixup_special_and_named_targets() {
        let p = [
            pend("kitty", "", -98, "special:magic"),
            pend("slack", "", -1337, "chat"),
        ];
        let now = [
            client("0x1", "slack", "", 1, "1"),
            client("0x2", "kitty", "", -98, "special:magic"),
        ];
        assert_eq!(
            correspond(&p, &[], &now),
            vec![
                Placement::InPlace {
                    pending: 0,
                    address: "0x2".into()
                },
                Placement::Move {
                    pending: 1,
                    address: "0x1".into(),
                    workspace: "name:chat".into()
                },
            ]
        );
    }

    #[test]
    fn fixup_unmapped_ignored() {
        let p = [pend("kitty", "", 3, "3")];
        let mut c = client("0x1", "kitty", "", 1, "1");
        c.mapped = false;
        assert!(correspond(&p, &[], &[c]).is_empty());
    }

    #[test]
    fn switch_plan_keeps_shared_closes_unrelated_and_spares_ignored() {
        let target = Layout {
            schema: crate::model::SCHEMA,
            name: "work".into(),
            saved_at: chrono::Utc::now(),
            monitors: Vec::new(),
            windows: vec![
                WindowEntry {
                    class: "foot".into(),
                    initial_class: "foot".into(),
                    workspace_id: 2,
                    workspace_name: "2".into(),
                    ..Default::default()
                },
                WindowEntry {
                    class: "firefox".into(),
                    initial_class: "firefox".into(),
                    workspace_id: 3,
                    workspace_name: "3".into(),
                    ..Default::default()
                },
            ],
            on_enter: None,
            on_leave: None,
        };
        let live = vec![
            client("0x1", "foot", "", 1, "1"),       // shared, wrong ws -> reposition
            client("0x2", "spotify", "", 4, "4"),    // unrelated -> close
            client("0x3", "encore-ui", "", 1, "1"),  // ignored -> spare!
            client("0x4", "firefox", "", 3, "3"),    // shared, right ws -> keep as-is
        ];
        let cfg = crate::config::Config::default();
        let (close, reposition) = plan_switch_actions(&target, &live, &cfg);
        assert_eq!(close, vec![1], "only spotify should be closed");
        assert_eq!(
            reposition,
            vec![(0, 0)],
            "foot on ws 1 should be moved to ws 2; firefox already in place"
        );
    }

    #[test]
    fn correspond_defers_ambiguous_transient_chrome_titles() {
        let p = [
            pend("google-chrome", "Docs - Google Chrome", 3, "3"),
            pend("google-chrome", "Mail - Google Chrome", 11, "11"),
        ];
        // While tabs are still loading ("New Tab - Google Chrome"), defer
        // falling back to arbitrary order so we don't swap WS 3 and WS 11.
        let loading = [client("0xa", "google-chrome", "New Tab - Google Chrome", 1, "1")];
        assert!(correspond_with_options(&p, &[], &loading, true).is_empty());

        // Once the real title loads, exact title match places it on WS 11.
        let loaded = [client("0xa", "google-chrome", "Mail - Google Chrome", 1, "1")];
        assert_eq!(
            correspond_with_options(&p, &[], &loaded, true),
            vec![Placement::Move {
                pending: 1,
                address: "0xa".into(),
                workspace: "11".into(),
            }]
        );

        // After the settle window expires (defer=false), unmatched titles still place.
        assert_eq!(
            correspond_with_options(&p, &[], &loading, false),
            vec![Placement::Move {
                pending: 0,
                address: "0xa".into(),
                workspace: "3".into(),
            }]
        );
    }

    #[test]
    fn correspond_exact_title_beats_wrong_window_on_target_workspace() {
        // Primary Chrome window (Docs) belonged on WS 4, secondary (Mail)
        // belonged on WS 5. Mail mapped first and consumed `exec [workspace 4 silent]`,
        // while Docs mapped onto active WS 1.
        let p = [
            pend("google-chrome", "Docs - Google Chrome", 4, "4"),
            pend("google-chrome", "Mail - Google Chrome", 5, "5"),
        ];
        // While Mail on WS 4 still has a transient title, don't let it steal WS 4.
        let loading = [client("0x1", "google-chrome", "Google Chrome", 4, "4")];
        assert!(correspond_with_options(&p, &[], &loading, true).is_empty());

        // Once the settle window expires (`defer = false`), fallback still resolves it.
        assert_eq!(
            correspond_with_options(&p, &[], &loading, false),
            vec![Placement::InPlace {
                pending: 0,
                address: "0x1".into(),
            }]
        );

        // Once both titles load, Mail moves 4->5 and Docs moves 1->4.
        let loaded = [
            client("0x1", "google-chrome", "Mail - Google Chrome", 4, "4"),
            client("0x2", "google-chrome", "Docs - Google Chrome", 1, "1"),
        ];
        assert_eq!(
            correspond_with_options(&p, &[], &loaded, true),
            vec![
                Placement::Move {
                    pending: 1,
                    address: "0x1".into(),
                    workspace: "5".into(),
                },
                Placement::Move {
                    pending: 0,
                    address: "0x2".into(),
                    workspace: "4".into(),
                },
            ]
        );

        // If one in-place window was transiently deferred while a sibling resolved
        // in the same pass, the subsequent fallback pass still records it InPlace
        // rather than issuing a redundant Move to its current workspace.
        let mixed = [
            client("0x1", "google-chrome", "Google Chrome", 4, "4"),
            client("0x2", "google-chrome", "Custom Title - Google Chrome", 5, "5"),
        ];
        assert_eq!(
            correspond_with_options(&p, &[], &mixed, true),
            vec![
                Placement::InPlace {
                    pending: 1,
                    address: "0x2".into(),
                },
                Placement::InPlace {
                    pending: 0,
                    address: "0x1".into(),
                },
            ]
        );
    }

    #[test]
    fn correspond_does_not_defer_settled_in_place_terminals() {
        let p = [
            pend("foot", "nvim a.rs", 1, "1"),
            pend("foot", "cargo test", 2, "2"),
        ];
        let fresh = [
            client("0x1", "foot", "~", 1, "1"),
            client("0x2", "foot", "~", 2, "2"),
        ];
        assert_eq!(
            correspond_with_options(&p, &[], &fresh, true),
            vec![
                Placement::InPlace {
                    pending: 0,
                    address: "0x1".into(),
                },
                Placement::InPlace {
                    pending: 1,
                    address: "0x2".into(),
                },
            ]
        );
    }

    #[test]
    fn leader_has_secondary_checks_active_sibling_same_pid() {
        let mut leader = entry("google-chrome", "Docs", 1, "1");
        leader.pid = 42;
        let mut sibling = entry("google-chrome", "Mail", 2, "2");
        sibling.pid = 42;
        sibling.secondary = true;
        let mut disabled_sibling = entry("google-chrome", "Notes", 3, "3");
        disabled_sibling.pid = 42;
        disabled_sibling.secondary = true;
        disabled_sibling.disabled = true;
        let mut other_pid_leader = entry("firefox", "Web", 4, "4");
        other_pid_leader.pid = 99;
        let mut zero_pid = entry("foot", "~", 5, "5");
        zero_pid.pid = 0;

        let layout = Layout {
            schema: crate::model::SCHEMA,
            name: "test".into(),
            saved_at: chrono::Utc::now(),
            monitors: vec![],
            windows: vec![
                leader,
                sibling,
                disabled_sibling,
                other_pid_leader,
                zero_pid,
            ],
            on_enter: None,
            on_leave: None,
        };

        assert!(leader_has_secondary(&layout, &layout.windows[0]));
        assert!(!leader_has_secondary(&layout, &layout.windows[1]));
        assert!(!leader_has_secondary(&layout, &layout.windows[3]));
        assert!(!leader_has_secondary(&layout, &layout.windows[4]));

        // Only a disabled secondary does not count.
        let mut only_disabled = layout.clone();
        only_disabled.windows[1].disabled = true;
        assert!(!leader_has_secondary(
            &only_disabled,
            &only_disabled.windows[0]
        ));
    }

    #[test]
    fn arrange_entries_includes_resolved_secondary_and_excludes_unlaunched_skipped() {
        let w_launched = entry("google-chrome", "Docs", 5, "5");
        let mut w_resolved_sec = entry("google-chrome", "Mail", 2, "2");
        w_resolved_sec.secondary = true;
        let w_already_running = entry("foot", "~", 1, "1");
        let mut w_disabled = entry("google-chrome", "Notes", 3, "3");
        w_disabled.secondary = true;
        w_disabled.disabled = true;

        let layout = Layout {
            schema: crate::model::SCHEMA,
            name: "test".into(),
            saved_at: chrono::Utc::now(),
            monitors: vec![],
            windows: vec![w_launched, w_resolved_sec, w_already_running, w_disabled],
            on_enter: None,
            on_leave: None,
        };

        // `launched` has idx 0; `resolved` has idx 0 (dup), idx 1 (secondary), idx 3 (disabled).
        // idx 2 was already running (`--missing`) and is NOT in `resolved`.
        let launched = vec![&layout.windows[0]];
        let resolved = vec![(0, "0x1".into()), (1, "0x2".into()), (3, "0x4".into())];
        let got = arrange_entries(&layout, &launched, &resolved);
        let ws: Vec<i32> = got.iter().map(|w| w.workspace_id).collect();
        assert_eq!(ws, vec![5, 2]);

        // Empty `launched` (e.g. `encore switch` keeping all windows) returns
        // all non-disabled layout entries.
        let all_got = arrange_entries(&layout, &[], &[]);
        let all_ws: Vec<i32> = all_got.iter().map(|w| w.workspace_id).collect();
        assert_eq!(all_ws, vec![5, 2, 1]);
    }

    #[test]
    fn normalize_title_strips_unread_counts_and_markers() {
        assert_eq!(
            normalize_title("Inbox (1) - user@example.com - Mail - Google Chrome"),
            "Inbox - user@example.com - Mail - Google Chrome"
        );
        assert_eq!(
            normalize_title("Inbox (24) - user@example.com - Mail - Google Chrome"),
            "Inbox - user@example.com - Mail - Google Chrome"
        );
        assert_eq!(
            normalize_title("Inbox - user@example.com - Mail - Google Chrome"),
            "Inbox - user@example.com - Mail - Google Chrome"
        );
        assert_eq!(normalize_title("(3) YouTube - Google Chrome"), "YouTube - Google Chrome");
        assert_eq!(
            normalize_title("• (99+) Discord | #dev - Google Chrome"),
            "Discord | #dev - Google Chrome"
        );
        assert_eq!(normalize_title("[2] Hacker News"), "Hacker News");
        assert_eq!(normalize_title("\u{200e}Google Gemini - Google Chrome"), "Google Gemini - Google Chrome");
    }

    #[test]
    fn correspond_disambiguates_duplicate_titles_by_creation_order() {
        // Two Chrome windows both have the exact same active tab title ("Inbox (1)")
        // but different background tabs: earlier window (order=1) belonged on WS 2,
        // later window (order=6) belonged on WS 1.
        let mut p_ws1 = pend("google-chrome", "Inbox (1) - Mail - Google Chrome", 1, "1");
        p_ws1.window_order = Some(6);
        let mut p_ws2 = pend("google-chrome", "Inbox (1) - Mail - Google Chrome", 2, "2");
        p_ws2.window_order = Some(1);
        let p = [p_ws1, p_ws2];

        let mut c_early = client("0x1", "google-chrome", "Inbox (1) - Mail - Google Chrome", 1, "1");
        c_early.stable_id = "18000030".into();
        let mut c_late = client("0x2", "google-chrome", "Inbox (1) - Mail - Google Chrome", 1, "1");
        c_late.stable_id = "18000035".into();

        // When only the earlier window has appeared on WS 1, defer instead of
        // letting it steal WS 1 before the second window maps.
        assert!(correspond_with_options(&p, &[], &[c_early.clone()], true).is_empty());

        // Once both appear (even passed in reverse slice order), creation order
        // pairs 18000030 -> WS 2 (order=1) and 18000035 -> WS 1 (order=6).
        assert_eq!(
            correspond_with_options(&p, &[], &[c_late, c_early], true),
            vec![
                Placement::Move {
                    pending: 1,
                    address: "0x1".into(),
                    workspace: "2".into(),
                },
                Placement::InPlace {
                    pending: 0,
                    address: "0x2".into(),
                },
            ]
        );
    }

    #[test]
    fn correspond_handles_unread_count_drift_with_duplicate_windows() {
        // Both windows saved as "Inbox (1)", then one receives an email during
        // reboot and reopens as "Inbox (2)".
        let mut p_ws1 = pend("google-chrome", "Inbox (1) - Mail - Google Chrome", 1, "1");
        p_ws1.window_order = Some(6);
        let mut p_ws2 = pend("google-chrome", "Inbox (1) - Mail - Google Chrome", 2, "2");
        p_ws2.window_order = Some(1);
        let p = [p_ws1, p_ws2];

        let mut c_early = client("0x1", "google-chrome", "Inbox (1) - Mail - Google Chrome", 1, "1");
        c_early.stable_id = "18000030".into();
        let mut c_late = client("0x2", "google-chrome", "Inbox (2) - Mail - Google Chrome", 1, "1");
        c_late.stable_id = "18000035".into();

        // Tier 1 defers because only 1 exact "Inbox (1)" exists; Tier 2
        // normalized title catches both immediately and pairs by creation order.
        let expected = vec![
            Placement::Move {
                pending: 1,
                address: "0x1".into(),
                workspace: "2".into(),
            },
            Placement::InPlace {
                pending: 0,
                address: "0x2".into(),
            },
        ];
        assert_eq!(correspond_with_options(&p, &[], &[c_early, c_late], true), expected);

        // Flipped drift: the *earlier* window drifted to "Inbox (2)" while the
        // *later* window stayed "Inbox (1)". Must pair in creation order under
        // both `defer = true` and `defer = false` (never letting Tier 1 zip
        // `c_late` onto `p_ws2` before Tier 2 runs).
        let mut c_early_drifted =
            client("0x1", "google-chrome", "Inbox (2) - Mail - Google Chrome", 1, "1");
        c_early_drifted.stable_id = "18000030".into();
        let mut c_late_same =
            client("0x2", "google-chrome", "Inbox (1) - Mail - Google Chrome", 1, "1");
        c_late_same.stable_id = "18000035".into();
        assert_eq!(
            correspond_with_options(
                &p,
                &[],
                &[c_early_drifted.clone(), c_late_same.clone()],
                true
            ),
            expected
        );
        assert_eq!(
            correspond_with_options(&p, &[], &[c_early_drifted, c_late_same], false),
            expected
        );

        // Complete title change on `c_early` while `c_late` kept "Inbox (1)":
        // post-settle Tier 3 must still pair both in creation order rather than
        // letting Tier 2 zip `c_late` onto `p_ws2`.
        let mut c_early_redirect =
            client("0x1", "google-chrome", "Sign In - Google Chrome", 1, "1");
        c_early_redirect.stable_id = "18000030".into();
        let mut c_late_kept =
            client("0x2", "google-chrome", "Inbox (1) - Mail - Google Chrome", 1, "1");
        c_late_kept.stable_id = "18000035".into();
        assert_eq!(
            correspond_with_options(&p, &[], &[c_early_redirect, c_late_kept], false),
            expected
        );
    }

    #[test]
    fn correspond_falls_back_to_creation_order_when_all_titles_changed() {
        let mut p_ws1 = pend("google-chrome", "App A - Google Chrome", 1, "1");
        p_ws1.window_order = Some(5);
        let mut p_ws2 = pend("google-chrome", "App B - Google Chrome", 2, "2");
        p_ws2.window_order = Some(2);
        let p = [p_ws1, p_ws2];

        let mut c_early = client("0x1", "google-chrome", "Sign In - Google Chrome", 1, "1");
        c_early.stable_id = "18000030".into();
        let mut c_late = client("0x2", "google-chrome", "Sign In - Google Chrome", 1, "1");
        c_late.stable_id = "18000035".into();

        // While settling (`defer = true`), do not let Tier 4 prematurely swap
        // `c_early` onto WS 1 before Tier 3 can run.
        assert!(
            correspond_with_options(&p, &[], &[c_late.clone(), c_early.clone()], true).is_empty()
        );

        // Post-settle (`defer = false`), creation order still maps early -> WS 2
        // and late -> WS 1 even though both titles changed completely.
        assert_eq!(
            correspond_with_options(&p, &[], &[c_late, c_early], false),
            vec![
                Placement::Move {
                    pending: 1,
                    address: "0x1".into(),
                    workspace: "2".into(),
                },
                Placement::InPlace {
                    pending: 0,
                    address: "0x2".into(),
                },
            ]
        );
    }

    #[test]
    fn correspond_mixed_unique_and_duplicate_titles_and_legacy_hyprland() {
        // Unique title ("Docs") resolves immediately while duplicate ("Inbox")
        // waits for its sibling.
        let mut p_docs = pend("google-chrome", "Docs - Google Chrome", 4, "4");
        p_docs.window_order = Some(0);
        let mut p_inbox1 = pend("google-chrome", "Inbox (1) - Mail - Google Chrome", 1, "1");
        p_inbox1.window_order = Some(2);
        let mut p_inbox2 = pend("google-chrome", "Inbox (1) - Mail - Google Chrome", 2, "2");
        p_inbox2.window_order = Some(1);
        let p = [p_docs, p_inbox1, p_inbox2];

        let mut c_docs = client("0x1", "google-chrome", "Docs - Google Chrome", 1, "1");
        c_docs.stable_id = "1800002f".into();
        let mut c_inbox = client("0x2", "google-chrome", "Inbox (1) - Mail - Google Chrome", 1, "1");
        c_inbox.stable_id = "18000030".into();

        assert_eq!(
            correspond_with_options(&p, &[], &[c_docs, c_inbox], true),
            vec![Placement::Move {
                pending: 0,
                address: "0x1".into(),
                workspace: "4".into(),
            }]
        );

        // Hyprland < 0.57 omits `stableId` (empty string): gracefully falls back
        // to normal title matching without stalling or panicking.
        let c_legacy = client("0x9", "google-chrome", "Inbox (1) - Mail - Google Chrome", 1, "1");
        assert_eq!(
            correspond_with_options(&p[1..], &[], &[c_legacy], true),
            vec![Placement::InPlace {
                pending: 0,
                address: "0x9".into(),
            }]
        );

        // Order-independent check when a `window_order: None` entry sits before
        // or between ordered entries sharing the same class+title.
        let p_none = pend("google-chrome", "Inbox (1) - Mail - Google Chrome", 3, "3");
        let p_none_first = [p_none.clone(), p[1].clone(), p[2].clone()];
        let p_none_mid = [p[1].clone(), p_none, p[2].clone()];
        let mut c_one = client("0xa", "google-chrome", "Inbox (1) - Mail - Google Chrome", 1, "1");
        c_one.stable_id = "18000040".into();
        assert_eq!(
            correspond_with_options(&p_none_first, &[], &[c_one.clone()], true).len(),
            1
        );
        assert_eq!(
            correspond_with_options(&p_none_mid, &[], &[c_one], true).len(),
            1
        );
    }

    #[test]
    fn remap_to_workspace_scales_geometry_and_updates_target() {
        let src_mon = MonitorInfo {
            id: 0,
            name: "eDP-1".into(),
            width: 2400,
            height: 1600,
            x: 0,
            y: 0,
            scale: 2.0, // logical 1200x800
            transform: 0,
            active_workspace_id: Some(5),
            active_workspace_name: Some("5".into()),
            focused: true,
        };
        let tpl = Layout {
            schema: crate::model::SCHEMA,
            name: "dev-ws".into(),
            saved_at: chrono::Utc::now(),
            monitors: vec![src_mon],
            windows: vec![WindowEntry {
                class: "foot".into(),
                initial_class: "foot".into(),
                workspace_id: 5,
                workspace_name: "5".into(),
                monitor: "eDP-1".into(),
                at: [0, 0],
                size: [600, 800], // left half of 1200x800
                ..Default::default()
            }],
            on_enter: None,
            on_leave: None,
        };
        let dst_mon = hypr::Monitor {
            id: 1,
            name: "DP-2".into(),
            width: 3840,
            height: 2160,
            x: 1500,
            y: 0,
            scale: 1.5, // logical 2560x1440
            transform: 0,
            active_workspace: hypr::WorkspaceRef {
                id: 12,
                name: "12".into(),
            },
            special_workspace: hypr::WorkspaceRef {
                id: 0,
                name: String::new(),
            },
            focused: true,
        };
        let stamped = remap_to_workspace(&tpl, 12, "12", &dst_mon);
        assert_eq!(stamped.windows[0].workspace_id, 12);
        assert_eq!(stamped.windows[0].monitor, "DP-2");
        assert_eq!(stamped.windows[0].at, [1500, 0]);
        assert_eq!(stamped.windows[0].size, [1280, 1440]); // exact left half of 2560x1440!
    }

    #[test]
    fn clamp_floating_effects_falls_back_to_laptop_when_saved_monitor_unplugged() {
        let w = WindowEntry {
            class: "encore-ui".into(),
            workspace_id: 2,
            workspace_name: "2".into(),
            monitor: "DP-2".into(), // unplugged!
            floating: true,
            at: [100, 100],
            size: [2000, 1300], // huge on 2560x1440 external monitor
            ..Default::default()
        };
        let laptop = hypr::Monitor {
            id: 0,
            name: "eDP-1".into(),
            width: 2400,
            height: 1600,
            x: 0,
            y: 0,
            scale: 1.6, // logical 1500x1000
            transform: 0,
            active_workspace: hypr::WorkspaceRef { id: 1, name: "1".into() },
            special_workspace: hypr::WorkspaceRef { id: 0, name: String::new() },
            focused: true,
        };
        let mut effects = vec![
            Effect::Workspace("2".into()),
            Effect::Float,
            Effect::Size(2000, 1300),
            Effect::Center,
        ];
        clamp_floating_effects(&mut effects, &w, &[laptop]);
        assert!(effects.contains(&Effect::Size(1468, 936)));
        assert!(effects.contains(&Effect::Center));
    }
}
