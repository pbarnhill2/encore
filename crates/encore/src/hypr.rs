//! Minimal Hyprland IPC client. Talks to the command socket (`.socket.sock`)
//! and the event socket (`.socket2.sock`) directly, so there is no dependency
//! on a wrapper crate that may lag behind Hyprland releases.

use anyhow::{anyhow, Context, Result};
use serde::Deserialize;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;

fn socket_dir() -> Result<PathBuf> {
    let runtime = std::env::var("XDG_RUNTIME_DIR").context("XDG_RUNTIME_DIR is not set")?;
    let sig = std::env::var("HYPRLAND_INSTANCE_SIGNATURE")
        .context("HYPRLAND_INSTANCE_SIGNATURE is not set; is Hyprland running?")?;
    Ok(PathBuf::from(runtime).join("hypr").join(sig))
}

/// Send one request to Hyprland's command socket and return the raw reply.
pub fn request(cmd: &str) -> Result<String> {
    let path = socket_dir()?.join(".socket.sock");
    let mut stream =
        UnixStream::connect(&path).with_context(|| format!("connecting to {}", path.display()))?;
    stream.write_all(cmd.as_bytes())?;
    stream.flush()?;
    let mut reply = String::new();
    stream.read_to_string(&mut reply)?;
    Ok(reply)
}

/// Send a `j/` request and decode the JSON reply.
pub fn request_json<T: for<'de> Deserialize<'de>>(cmd: &str) -> Result<T> {
    let raw = request(&format!("j/{cmd}"))?;
    serde_json::from_str(&raw).with_context(|| format!("decoding reply to `{cmd}`: {raw}"))
}

/// Quote a string as a Lua string literal.
pub fn lua_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            // Lua's `\ddd` reads up to three digits, so always write three:
            // `\1` followed by a literal `2` would otherwise decode as `\12`.
            c if (c as u32) < 0x20 || c == '\x7f' => out.push_str(&format!("\\{:03}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Evaluate Lua inside Hyprland (0.56+ routes IPC through its Lua API).
///
/// On 0.56.2 a successful eval replies `ok` whatever the code returns, and a
/// Lua error (syntax error, `error(...)`) replies `error: <message>`. A failed
/// dispatch is *not* a Lua error: `hl.dispatch` returns `{ ok = false, error
/// = ... }` and the eval still replies `ok`. Use [`dispatch`] for dispatchers.
pub fn eval(code: &str) -> Result<String> {
    let reply = request(&format!("eval {code}"))?;
    let trimmed = reply.trim();
    if trimmed.starts_with("error") {
        Err(anyhow!("hyprland: {trimmed}"))
    } else if trimmed.is_empty() {
        Err(anyhow!("hyprland: empty reply to eval"))
    } else {
        Ok(reply)
    }
}

/// Lua that runs `dispatcher` (an `hl.dsp...` expression) and raises a Lua
/// error when the dispatch reports failure, so that `eval` sees it.
fn dispatch_lua(dispatcher: &str) -> String {
    format!(
        "local r = hl.dispatch({dispatcher}) \
         if type(r) == \"table\" and r.ok == false then error(tostring(r.error or \"dispatch failed\"), 0) end"
    )
}

/// Run a dispatcher expression and fail if Hyprland reports that it failed.
pub fn dispatch(dispatcher: &str) -> Result<()> {
    eval(&dispatch_lua(dispatcher))?;
    Ok(())
}

/// The `exec` argument with inline rules, e.g. `[workspace 3 silent; float] kitty`.
pub fn exec_arg(rules: &str, cmd: &str) -> String {
    if rules.is_empty() {
        cmd.to_string()
    } else {
        format!("[{rules}] {cmd}")
    }
}

/// Launch a command through the `exec` dispatcher with inline window rules,
/// e.g. `exec_with_rules("workspace 3 silent; float", "kitty")`.
///
/// Fails if Hyprland could not parse the rules or start the process; it says
/// nothing about whether a window appears later.
pub fn exec_with_rules(rules: &str, cmd: &str) -> Result<()> {
    dispatch(&format!(
        "hl.dsp.exec_cmd({})",
        lua_string(&exec_arg(rules, cmd))
    ))
}

/// Lua that moves the window at `address` to `workspace` (a workspace
/// selector such as `3`, `name:chat` or `special:magic`) without following it.
/// The window is resolved first: given a selector that matches nothing, the
/// move dispatcher falls back to the focused window.
fn move_silent_lua(address: &str, workspace: &str) -> String {
    let sel = lua_string(&format!("address:{address}"));
    let missing = lua_string(&format!("window {address} is gone"));
    format!(
        "local w = hl.get_window({sel}) if w == nil then error({missing}, 0) end {}",
        dispatch_lua(&format!(
            "hl.dsp.window.move({{ workspace = {}, follow = false, window = w }})",
            lua_string(workspace)
        ))
    )
}

/// Move a window to a workspace silently (no focus or workspace change).
pub fn move_to_workspace_silent(address: &str, workspace: &str) -> Result<()> {
    if !is_address(address) {
        return Err(anyhow!("not a window address: {address}"));
    }
    eval(&move_silent_lua(address, workspace))?;
    Ok(())
}

/// Lua that moves a window to `workspace` and restores its non-workspace state
/// (floating, size, position/center, pin, maximize/fullscreen) in one eval.
/// Used by `fix_placement` so fallback-placed windows keep their full geometry
/// and flags, not just their workspace.
fn apply_window_state_lua(
    address: &str,
    workspace: &str,
    floating: bool,
    size: Option<(i32, i32)>,
    pos: Option<(i32, i32)>,
    center: bool,
    pinned: bool,
    fullscreen: i32,
) -> String {
    let sel = lua_string(&format!("address:{address}"));
    let missing = lua_string(&format!("window {address} is gone"));
    let mut lua = format!(
        "local w = hl.get_window({sel}) if w == nil then error({missing}, 0) end"
    );
    // Clear active fullscreen/maximize before changing float/workspace state so
    // Hyprland accepts the geometry and tiling transitions cleanly.
    if fullscreen == 0 {
        lua.push_str(
            " if (w.fullscreen or 0) == 1 then pcall(function() hl.dispatch(hl.dsp.window.fullscreen({ mode = \"maximized\", action = \"unset\", window = w })) end) elseif (w.fullscreen or 0) ~= 0 then pcall(function() hl.dispatch(hl.dsp.window.fullscreen({ mode = \"fullscreen\", action = \"unset\", window = w })) end) end",
        );
    }
    // Unpin before unfloating: pinned windows in Hyprland must remain floating.
    if !pinned {
        lua.push_str(
            " if w.pinned then pcall(function() hl.dispatch(hl.dsp.window.pin({ action = \"disable\", window = w })) end) end",
        );
    }
    lua.push(' ');
    lua.push_str(&dispatch_lua(&format!(
        "hl.dsp.window.move({{ workspace = {}, follow = false, window = w }})",
        lua_string(workspace)
    )));
    if floating {
        lua.push_str(" pcall(function() hl.dispatch(hl.dsp.window.float({ action = \"enable\", window = w })) end)");
        if let Some((w, h)) = size {
            if w > 0 && h > 0 {
                lua.push_str(&format!(
                    " pcall(function() hl.dispatch(hl.dsp.window.resize({{ x = {w}, y = {h}, relative = false, window = w }})) end)"
                ));
            }
        }
        if let Some((x, y)) = pos {
            lua.push_str(&format!(
                " pcall(function() hl.dispatch(hl.dsp.window.move({{ x = {x}, y = {y}, relative = false, window = w }})) end)"
            ));
        } else if center {
            lua.push_str(" pcall(function() hl.dispatch(hl.dsp.window.center({ window = w })) end)");
        }
    } else {
        lua.push_str(
            " if w.floating then pcall(function() hl.dispatch(hl.dsp.window.float({ action = \"disable\", window = w })) end) end",
        );
    }
    if pinned {
        lua.push_str(
            " if not w.pinned then pcall(function() hl.dispatch(hl.dsp.window.pin({ action = \"enable\", window = w })) end) end",
        );
    }
    match fullscreen {
        1 => lua.push_str(
            " pcall(function() hl.dispatch(hl.dsp.window.fullscreen({ mode = \"maximized\", action = \"set\", window = w })) end)",
        ),
        2 | 3 => lua.push_str(
            " pcall(function() hl.dispatch(hl.dsp.window.fullscreen({ mode = \"fullscreen\", action = \"set\", window = w })) end)",
        ),
        _ => {}
    }
    lua
}

/// Toggle a window's floating state explicitly (`enable` or `disable`).
pub fn set_window_floating(address: &str, floating: bool) -> Result<()> {
    if !is_address(address) {
        return Err(anyhow!("not a window address: {address}"));
    }
    let sel = lua_string(&format!("address:{address}"));
    let action = if floating { "enable" } else { "disable" };
    eval(&format!(
        "local w = hl.get_window({sel}) if w ~= nil then hl.dispatch(hl.dsp.window.float({{ action = \"{action}\", window = w }})) end"
    ))?;
    Ok(())
}

/// Move a window to `workspace` and apply its saved floating/geometry/pin/
/// fullscreen state in a single Lua eval.
#[allow(clippy::too_many_arguments)]
pub fn apply_window_state(
    address: &str,
    workspace: &str,
    floating: bool,
    size: Option<(i32, i32)>,
    pos: Option<(i32, i32)>,
    center: bool,
    pinned: bool,
    fullscreen: i32,
) -> Result<()> {
    if !is_address(address) {
        return Err(anyhow!("not a window address: {address}"));
    }
    eval(&apply_window_state_lua(
        address, workspace, floating, size, pos, center, pinned, fullscreen,
    ))?;
    Ok(())
}

/// Switch focus to a workspace selector (e.g. `"3"`, `"name:chat"`).
pub fn focus_workspace(workspace: &str) -> Result<()> {
    dispatch(&format!(
        "hl.dsp.focus({{ workspace = {} }})",
        lua_string(workspace)
    ))
}

/// Switch focus to a monitor by name (e.g. `"eDP-1"`).
pub fn focus_monitor(monitor: &str) -> Result<()> {
    dispatch(&format!(
        "hl.dsp.focus({{ monitor = {} }})",
        lua_string(monitor)
    ))
}

/// Lua that moves `workspace` (e.g. `"11"`, `"name:chat"`) onto `monitor`
/// (e.g. `"DP-2"`) without stealing focus.
fn move_workspace_to_monitor_lua(workspace: &str, monitor: &str) -> String {
    dispatch_lua(&format!(
        "hl.dsp.workspace.move({{ workspace = {}, monitor = {} }})",
        lua_string(workspace),
        lua_string(monitor)
    ))
}

/// Move a workspace onto a specific connected monitor (used on multi-monitor
/// restore, dock/undock, and wake-from-sleep reflow).
pub fn move_workspace_to_monitor(workspace: &str, monitor: &str) -> Result<()> {
    if workspace.is_empty() || monitor.is_empty() {
        return Ok(());
    }
    eval(&move_workspace_to_monitor_lua(workspace, monitor))?;
    Ok(())
}

/// Set a workspace's tiled layout (e.g. `"dwindle"`, `"scrolling"`, `"master"`).
/// Uses Omarchy's `o.workspace_mode` when defined on a numbered workspace,
/// falling back to Hyprland's native `hl.workspace_rule`.
pub fn set_workspace_layout(workspace: &str, layout: &str) -> Result<()> {
    let ws = lua_string(workspace);
    let lay = lua_string(layout);
    let lua = format!(
        "if type(o) == \"table\" and type(o.workspace_mode) == \"function\" \
         and ({lay} == \"dwindle\" or {lay} == \"scrolling\" or {lay} == \"floating\") then \
           o.workspace_mode({{ workspace = {ws}, mode = {lay} }}) \
         elseif type(hl.workspace_rule) == \"function\" then \
           hl.workspace_rule({{ workspace = {ws}, layout = {lay} }}) \
         else \
           error(\"workspace layout switching is not supported\", 0) \
         end"
    );
    eval(&lua)?;
    Ok(())
}

/// Promote the window at `address` to master in a `master`-layout workspace
/// without changing the user's current workspace if possible.
pub fn swap_with_master(address: &str) -> Result<()> {
    if !is_address(address) {
        return Err(anyhow!("not a window address: {address}"));
    }
    let sel = lua_string(&format!("address:{address}"));
    let missing = lua_string(&format!("window {address} is gone"));
    let lua = format!(
        "local w = hl.get_window({sel}) if w == nil then error({missing}, 0) end \
         local prev = hl.get_active_window and hl.get_active_window() or nil \
         hl.dispatch(hl.dsp.focus({{ window = w }})) \
         hl.dispatch(hl.dsp.layout(\"swapwithmaster\")) \
         if prev ~= nil then pcall(function() hl.dispatch(hl.dsp.focus({{ window = prev }})) end) end"
    );
    eval(&lua)?;
    Ok(())
}

/// Lua that asks Hyprland to gracefully close the window at `address`.
fn close_window_lua(address: &str) -> String {
    let sel = lua_string(&format!("address:{address}"));
    format!(
        "local w = hl.get_window({sel}) if w ~= nil then {} end",
        dispatch_lua("hl.dsp.window.close({ window = w })")
    )
}

/// Gracefully close the window at `address` (equivalent to Super+W; apps with
/// unsaved changes keep their normal save prompt).
pub fn close_window(address: &str) -> Result<()> {
    if !is_address(address) {
        return Err(anyhow!("not a window address: {address}"));
    }
    eval(&close_window_lua(address))?;
    Ok(())
}

/// Resize a window to an exact pixel size (`width x height`). Used for
/// restoring column widths in `scrolling` layout workspaces.
pub fn resize_window(address: &str, width: i32, height: i32) -> Result<()> {
    if !is_address(address) {
        return Err(anyhow!("not a window address: {address}"));
    }
    if width <= 0 || height <= 0 {
        return Ok(());
    }
    let sel = lua_string(&format!("address:{address}"));
    let lua = format!(
        "local w = hl.get_window({sel}) if w ~= nil then \
         pcall(function() hl.dispatch(hl.dsp.window.resize({{ x = {width}, y = {height}, relative = false, window = w }})) end) end"
    );
    eval(&lua)?;
    Ok(())
}

/// Lua that stacks `addrs[1..]` into a Hyprland tab group anchored on `addrs[0]`
/// in order, then activates tab 1 and restores the previously focused window.
fn group_windows_lua(addrs: &[String]) -> String {
    let mut lua = String::from(
        "local prev = hl.get_active_window and hl.get_active_window() or nil \
         local W = {} ",
    );
    for (i, a) in addrs.iter().enumerate() {
        let sel = lua_string(&format!("address:{a}"));
        lua.push_str(&format!("W[{}] = hl.get_window({sel}) ", i + 1));
    }
    lua.push_str(
        "if W[1] == nil then error(\"group anchor window is gone\", 0) end \
         local function in_group(w) \
           if w == nil then return false end \
           local g = w.grouped \
           return type(g) == \"table\" and #g > 0 \
         end \
         hl.dispatch(hl.dsp.focus({ window = W[1] })) \
         if not in_group(W[1]) then hl.dispatch(hl.dsp.group.toggle()) end \
         for i = 2, #W do \
           local m = W[i] \
           if m ~= nil then \
             hl.dispatch(hl.dsp.focus({ window = m })) \
             local joined = false \
             for _, dir in ipairs({\"l\", \"r\", \"u\", \"d\"}) do \
               local r = hl.dispatch(hl.dsp.window.move({ into_group = dir })) \
               if type(r) ~= \"table\" or r.ok ~= false then \
                 local cur = hl.get_window(\"address:\" .. tostring(m.address or \"\")) \
                 if in_group(cur) then joined = true break end \
               end \
             end \
             if not joined then \
               pcall(function() \
                 hl.dispatch(hl.dsp.window.float({ action = \"enable\", window = m })) \
                 hl.dispatch(hl.dsp.focus({ window = W[1] })) \
                 hl.dispatch(hl.dsp.window.float({ action = \"disable\", window = m })) \
                 hl.dispatch(hl.dsp.focus({ window = m })) \
                 for _, dir in ipairs({\"l\", \"r\", \"u\", \"d\"}) do \
                   hl.dispatch(hl.dsp.window.move({ into_group = dir })) \
                 end \
               end) \
             end \
           end \
         end \
         pcall(function() hl.dispatch(hl.dsp.focus({ window = W[1] })) hl.dispatch(hl.dsp.group.active({ index = 1 })) end) \
         if prev ~= nil then pcall(function() hl.dispatch(hl.dsp.focus({ window = prev })) end) end",
    );
    lua
}

/// Group `addrs` into a single Hyprland tab group in the given tab order.
pub fn group_windows(addrs: &[String]) -> Result<()> {
    if addrs.len() < 2 {
        return Ok(());
    }
    if let Some(bad) = addrs.iter().find(|a| !is_address(a)) {
        return Err(anyhow!("not a window address: {bad}"));
    }
    eval(&group_windows_lua(addrs))?;
    Ok(())
}

/// Quote `s` for a regular expression (Hyprland matches rules with RE2) so
/// that it matches exactly itself, as RE2's `QuoteMeta` does: ASCII
/// characters other than letters, digits and `_` get a backslash, NUL is
/// written `\x00`, and everything else is left alone. Non-ASCII characters
/// must stay unescaped: RE2 rejects a backslash before one, and a rule whose
/// pattern does not compile matches nothing.
pub fn regex_quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() * 2);
    for c in s.chars() {
        if c == '\0' {
            out.push_str("\\x00");
        } else if c.is_ascii() && !c.is_ascii_alphanumeric() && c != '_' {
            out.push('\\');
            out.push(c);
        } else {
            out.push(c);
        }
    }
    out
}

/// The value of a window rule field.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RuleValue {
    /// A flag such as `float = true`.
    On,
    /// A string such as `workspace = "3 silent"` or `size = "640 480"`.
    Str(String),
}

impl RuleValue {
    fn lua(&self) -> String {
        match self {
            RuleValue::On => "true".into(),
            RuleValue::Str(s) => lua_string(s),
        }
    }
}

/// Global Lua table, inside Hyprland, with the generation of the latest
/// install of each temporary rule by name (see [`temp_rule_install_lua`]).
const TEMP_RULE_GENERATIONS: &str = "encore_temp_rules";

/// The `hl.window_rule` call that declares the named rule `name`, enabled,
/// for windows whose `match_key` (e.g. `initial_class`) matches `pattern`.
///
/// Redeclaring a rule by name on 0.56.2 merges into the earlier declaration:
/// fields and match keys left out keep their old values. Callers that reuse
/// a name must therefore always give it the same fields and match key.
pub fn window_rule_lua(
    name: &str,
    match_key: &str,
    pattern: &str,
    fields: &[(&str, RuleValue)],
) -> String {
    let mut spec = format!(
        "name = {}, enabled = true, match = {{ {match_key} = {} }}",
        lua_string(name),
        lua_string(pattern)
    );
    for (k, v) in fields {
        spec.push_str(&format!(", {k} = {}", v.lua()));
    }
    format!("hl.window_rule({{ {spec} }})")
}

/// Lua that turns the named rule off. The rule itself stays declared (and
/// off) until the config is reloaded.
pub fn rule_disable_lua(name: &str) -> String {
    format!(
        "hl.window_rule({{ name = {}, enabled = false }})",
        lua_string(name)
    )
}

/// Lua that declares a temporary rule (see [`window_rule_lua`]) and has
/// Hyprland itself turn it off after `expire`, in case whoever installed it
/// dies before doing so. Each install bumps a generation kept in a global
/// table, and the timer only turns the rule off if no later install of the
/// same name happened since: a timer left over from an earlier holder of
/// the name must not cut a newer rule short.
pub fn temp_rule_install_lua(
    name: &str,
    match_key: &str,
    pattern: &str,
    fields: &[(&str, RuleValue)],
    expire: std::time::Duration,
) -> String {
    let g = TEMP_RULE_GENERATIONS;
    let n = lua_string(name);
    format!(
        "{g} = {g} or {{}} local g = ({g}[{n}] or 0) + 1 {g}[{n}] = g \
         {rule} \
         hl.timer(function() if {g}[{n}] == g then {off} end end, {{ type = \"oneshot\", timeout = {ms} }})",
        rule = window_rule_lua(name, match_key, pattern, fields),
        off = rule_disable_lua(name),
        ms = expire.as_millis().max(1)
    )
}

/// Install a temporary rule (see [`temp_rule_install_lua`]). If the eval
/// fails part-way, the rule is turned off again before the error returns.
pub fn install_temp_rule(
    name: &str,
    match_key: &str,
    pattern: &str,
    fields: &[(&str, RuleValue)],
    expire: std::time::Duration,
) -> Result<()> {
    if let Err(e) = eval(&temp_rule_install_lua(
        name, match_key, pattern, fields, expire,
    )) {
        let _ = disable_rule(name);
        return Err(e);
    }
    Ok(())
}

/// Turn a named rule off.
pub fn disable_rule(name: &str) -> Result<()> {
    eval(&rule_disable_lua(name))?;
    Ok(())
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceRef {
    /// Absent in Hyprland 0.57+ when `specialWorkspace` is empty.
    #[serde(default)]
    pub id: i32,
    #[serde(default)]
    pub name: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Client {
    pub address: String,
    #[serde(default)]
    pub mapped: bool,
    #[serde(default)]
    pub hidden: bool,
    pub at: [i32; 2],
    pub size: [i32; 2],
    pub workspace: WorkspaceRef,
    #[serde(default)]
    pub floating: bool,
    pub monitor: i32,
    #[serde(default)]
    pub class: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub initial_class: String,
    #[serde(default)]
    pub initial_title: String,
    pub pid: i32,
    #[serde(default)]
    pub xwayland: bool,
    #[serde(default)]
    pub pinned: bool,
    #[serde(default)]
    pub fullscreen: i32,
    #[serde(default)]
    pub tags: Vec<String>,
    /// Addresses of the windows in this window's group; empty if ungrouped.
    #[serde(default)]
    pub grouped: Vec<String>,
    /// Hyprland 0.57+ monotonic window creation identifier (hex string, e.g.
    /// `"18000031"`). Empty on older Hyprland versions.
    #[serde(default)]
    pub stable_id: String,
}

/// Parse Hyprland's `stableId` field (a monotonic hex string, e.g. `"18000031"`).
pub fn parse_stable_id(s: &str) -> Option<u64> {
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return None;
    }
    let hex = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
        .unwrap_or(trimmed);
    u64::from_str_radix(hex, 16).ok()
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Monitor {
    pub id: i32,
    pub name: String,
    pub width: i32,
    pub height: i32,
    pub x: i32,
    pub y: i32,
    pub scale: f32,
    pub transform: i32,
    pub active_workspace: WorkspaceRef,
    /// The special workspace shown on this monitor; id 0 when none.
    #[serde(default)]
    pub special_workspace: WorkspaceRef,
    #[serde(default)]
    pub focused: bool,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Workspace {
    #[serde(default)]
    pub id: i32,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub monitor: String,
    #[serde(default)]
    pub windows: i32,
    #[serde(default)]
    pub hasfullscreen: bool,
    /// The workspace's tiled layout, e.g. `dwindle` (Hyprland 0.56+).
    #[serde(default)]
    pub tiled_layout: String,
}

pub fn clients() -> Result<Vec<Client>> {
    request_json("clients")
}

pub fn monitors() -> Result<Vec<Monitor>> {
    request_json("monitors")
}

pub fn workspaces() -> Result<Vec<Workspace>> {
    request_json("workspaces")
}

/// Where the pointer is, in global layout coordinates (rounded down).
pub fn cursor_pos() -> Result<(i32, i32)> {
    #[derive(Deserialize)]
    struct Pos {
        x: i32,
        y: i32,
    }
    let p: Pos = request_json("cursorpos")?;
    Ok((p.x, p.y))
}

/// One config value as `getoption` reports it: `{"option": ..., "int": 2}`,
/// or with `bool`, `float`, `str` or `css` instead of `int`.
pub fn option(name: &str) -> Result<serde_json::Value> {
    request_json(&format!("getoption {name}"))
}

/// A numeric (or boolean) option.
pub fn option_num(name: &str) -> Result<f64> {
    option_value_num(&option(name)?).ok_or_else(|| anyhow!("option {name} is not a number"))
}

fn option_value_num(v: &serde_json::Value) -> Option<f64> {
    if let Some(n) = v
        .get("int")
        .and_then(|x| x.as_f64())
        .or_else(|| v.get("float").and_then(|x| x.as_f64()))
    {
        return Some(n);
    }
    if let Some(b) = v.get("bool").and_then(|x| x.as_bool()) {
        return Some(if b { 1.0 } else { 0.0 });
    }
    // CSS-style gaps, "top right bottom left": take the first value.
    v.get("css")
        .and_then(|x| x.as_str())
        .and_then(|s| s.split_whitespace().next())
        .and_then(|s| s.parse().ok())
}

/// The dwindle settings the tiling planner needs, read from the live config.
pub fn dwindle_config() -> Result<crate::tiling::DwindleConfig> {
    let border = option_num("general:border_size")?;
    Ok(crate::tiling::DwindleConfig {
        force_split: option_num("dwindle:force_split")? as i64,
        preserve_split: option_num("dwindle:preserve_split")? != 0.0,
        smart_split: option_num("dwindle:smart_split")? != 0.0,
        use_active_for_splits: option_num("dwindle:use_active_for_splits")? != 0.0,
        split_width_multiplier: option_num("dwindle:split_width_multiplier")?,
        default_split_ratio: option_num("dwindle:default_split_ratio")?,
        border,
        gaps_in: option_num("general:gaps_in")?,
        grab: if option_num("general:resize_on_border")? != 0.0 {
            border + option_num("general:extend_border_grab_area")?
        } else {
            0.0
        },
    })
}

fn is_address(a: &str) -> bool {
    a.len() > 2 && a.starts_with("0x") && a[2..].chars().all(|c| c.is_ascii_hexdigit())
}

/// The dwindle options a tiling plan overrides while it runs. Their values
/// are read at the start of the eval and written back at its end.
pub const TILING_OPTIONS: [&str; 7] = [
    "use_active_for_splits",
    "smart_split",
    "preserve_split",
    "split_bias",
    "force_split",
    "split_width_multiplier",
    "default_split_ratio",
];

/// Lua that runs a tiling plan in one go. Hyprland runs an eval to the end
/// before it handles any input, so the pointer cannot move and no window
/// can open half-way, and the intermediate states are never drawn.
///
/// - `pointer`: for a workspace on screen, where the plan expects the
///   pointer; the chunk refuses to start if it is elsewhere.
/// - Every window is resolved first, so that a dispatcher is never handed a
///   missing window (it would act on the focused one).
/// - The dwindle options in [`TILING_OPTIONS`] are read, then overridden for
///   the plan (`use_active_for_splits = false`, so that an un-floated window
///   splits the oldest node instead of the one under the pointer, and per
///   insertion the direction, side and ratio). They are written back with
///   the values read, in a protected call, whatever happened: success, a
///   failed dispatch or a Lua error. Only runtime values change; no config
///   file is touched.
/// - If a step fails, every window the plan floated is put back into the
///   tiling before the options are restored and the error is raised.
///
/// `fail_after` injects an error after that many ops (for testing the
/// recovery path live; see `ENCORE_TILING_FAIL_AFTER`).
fn tiling_lua(
    addrs: &[String],
    ops: &[crate::tiling::Op],
    pointer: Option<(i32, i32)>,
    monitor: Option<crate::tiling::Rect>,
    fail_after: Option<usize>,
) -> String {
    use crate::tiling::Op;
    let mut lua = String::new();
    if let Some((x, y)) = pointer {
        lua.push_str(&format!(
            "local c = hl.get_cursor_pos() \
             if c == nil or math.floor(c.x) ~= {x} or math.floor(c.y) ~= {y} then error(\"pointer moved\", 0) end "
        ));
    }
    lua.push_str("local W = {} ");
    for (i, a) in addrs.iter().enumerate() {
        let sel = lua_string(&format!("address:{a}"));
        let gone = lua_string(&format!("window {a} is gone"));
        lua.push_str(&format!(
            "W[{n}] = hl.get_window({sel}) if W[{n}] == nil then error({gone}, 0) end ",
            n = i + 1
        ));
    }
    let keys: Vec<String> = TILING_OPTIONS.iter().map(|k| lua_string(k)).collect();
    lua.push_str(&format!(
        "local orig = {{}} \
         for _, k in ipairs({{ {keys} }}) do local v = hl.get_config(\"dwindle.\" .. k) \
         if v == nil then error(\"dwindle.\" .. k .. \" is unknown\", 0) end orig[k] = v end \
         local floated = {{}} \
         local function D(x) local r = hl.dispatch(x) \
         if type(r) == \"table\" and r.ok == false then error(tostring(r.error or \"dispatch failed\"), 0) end end \
         local function S(t) hl.config({{ dwindle = t }}) end \
         local ok, err = pcall(function() \
         S({{ use_active_for_splits = false, smart_split = false, preserve_split = true, split_bias = 0 }}) ",
        keys = keys.join(", ")
    ));
    for (i, op) in ops.iter().enumerate() {
        if fail_after == Some(i) {
            lua.push_str("error(\"injected failure\", 0) ");
        }
        match *op {
            Op::Float(w) => lua.push_str(&format!(
                "D(hl.dsp.window.float({{ action = \"enable\", window = W[{n}] }})) floated[{n}] = true ",
                n = w + 1
            )),
            Op::Cover(w) => {
                let m = monitor.unwrap_or(crate::tiling::Rect::new(0.0, 0.0, 1.0, 1.0));
                lua.push_str(&format!(
                    "D(hl.dsp.window.resize({{ x = {w:.0}, y = {h:.0}, relative = false, window = W[{n}] }})) \
                     D(hl.dsp.window.move({{ x = {x:.0}, y = {y:.0}, relative = false, window = W[{n}] }})) ",
                    w = m.w,
                    h = m.h,
                    x = m.x,
                    y = m.y,
                    n = w + 1
                ));
            }
            Op::Insert { win, side_by_side, new_first, ratio, near_pointer } => lua.push_str(&format!(
                "S({{ use_active_for_splits = {near}, force_split = {fs}, split_width_multiplier = {mult:?}, default_split_ratio = {r:?} }}) \
                 D(hl.dsp.window.float({{ action = \"disable\", window = W[{n}] }})) floated[{n}] = nil ",
                near = near_pointer,
                fs = if new_first { 1 } else { 2 },
                mult = if side_by_side {
                    crate::tiling::MULT_SIDE
                } else {
                    crate::tiling::MULT_STACK
                },
                // Six decimal places round the bounds back outside the f32 range.
                r = ratio.clamp(
                    f64::from(crate::tiling::MIN_RATIO as f32),
                    f64::from(crate::tiling::MAX_RATIO as f32),
                ),
                n = win + 1
            )),
            Op::Resize { win, dx, dy } => lua.push_str(&format!(
                "D(hl.dsp.window.resize({{ x = {dx:.4}, y = {dy:.4}, relative = true, window = W[{}] }})) ",
                win + 1
            )),
        }
    }
    if fail_after.is_some_and(|n| n >= ops.len()) {
        lua.push_str("error(\"injected failure\", 0) ");
    }
    lua.push_str(
        "end) \
         if not ok then \
         for i in pairs(floated) do pcall(function() hl.dispatch(hl.dsp.window.float({ action = \"disable\", window = W[i] })) end) end \
         end \
         local rok, rerr = pcall(S, orig) \
         if not ok then error(err, 0) end \
         if not rok then error(\"restoring the dwindle settings failed: \" .. tostring(rerr), 0) end",
    );
    lua
}

/// Run a tiling plan: `ops` refer to windows by index into `addrs`.
/// `pointer` and `monitor` are given for a workspace on screen (see
/// [`crate::tiling::Placement::Visible`]).
pub fn run_tiling(
    addrs: &[String],
    ops: &[crate::tiling::Op],
    pointer: Option<(i32, i32)>,
    monitor: Option<crate::tiling::Rect>,
) -> Result<()> {
    if let Some(bad) = addrs.iter().find(|a| !is_address(a)) {
        return Err(anyhow!("not a window address: {bad}"));
    }
    let fail_after = std::env::var("ENCORE_TILING_FAIL_AFTER")
        .ok()
        .and_then(|v| v.parse().ok());
    eval(&tiling_lua(addrs, ops, pointer, monitor, fail_after))?;
    Ok(())
}

/// One line from the event socket, split into `name` and the raw payload.
#[derive(Debug, Clone)]
pub struct Event {
    pub name: String,
    pub data: String,
}

/// Name of the synthetic event yielded when no real event arrived within
/// the tick interval. Lets callers run timers without a second thread.
pub const TICK: &str = "_tick";

/// Stream events from `.socket2.sock`. Ends when Hyprland exits.
pub struct Events {
    reader: BufReader<UnixStream>,
    /// Bytes of a line that was cut short by a read timeout.
    pending: String,
}

impl Events {
    /// Connect and yield a `TICK` event whenever `tick` passes without data.
    pub fn connect(tick: std::time::Duration) -> Result<Self> {
        let path = socket_dir()?.join(".socket2.sock");
        let stream = UnixStream::connect(&path)
            .with_context(|| format!("connecting to {}", path.display()))?;
        stream.set_read_timeout(Some(tick.max(std::time::Duration::from_millis(1))))?;
        Ok(Self {
            reader: BufReader::new(stream),
            pending: String::new(),
        })
    }

    /// Update the read timeout before the next `next()` call, so callers can
    /// sleep until their next deadline without periodic polling wakeups.
    pub fn set_timeout(&mut self, timeout: std::time::Duration) -> Result<()> {
        self.reader
            .get_ref()
            .set_read_timeout(Some(timeout.max(std::time::Duration::from_millis(1))))?;
        Ok(())
    }
}

impl Iterator for Events {
    type Item = Result<Event>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            match self.reader.read_line(&mut self.pending) {
                Ok(0) => return None,
                Ok(_) => {
                    let line = std::mem::take(&mut self.pending);
                    let line = line.trim_end();
                    let (name, data) = line.split_once(">>").unwrap_or((line, ""));
                    return Some(Ok(Event {
                        name: name.to_string(),
                        data: data.to_string(),
                    }));
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    return Some(Ok(Event {
                        name: TICK.to_string(),
                        data: String::new(),
                    }));
                }
                Err(e) => return Some(Err(e.into())),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Decode a Lua short string literal (the subset `lua_string` emits).
    fn lua_decode(lit: &str) -> String {
        let inner = lit
            .strip_prefix('"')
            .and_then(|s| s.strip_suffix('"'))
            .expect("quoted");
        let mut out = String::new();
        let mut chars = inner.chars().peekable();
        while let Some(c) = chars.next() {
            if c != '\\' {
                assert_ne!(c, '"', "unescaped quote in {lit}");
                out.push(c);
                continue;
            }
            match chars.next().expect("dangling backslash") {
                'n' => out.push('\n'),
                'r' => out.push('\r'),
                't' => out.push('\t'),
                '"' => out.push('"'),
                '\\' => out.push('\\'),
                d if d.is_ascii_digit() => {
                    // Lua reads up to three decimal digits.
                    let mut n = d.to_digit(10).unwrap();
                    for _ in 0..2 {
                        match chars.peek() {
                            Some(d) if d.is_ascii_digit() => {
                                n = n * 10 + d.to_digit(10).unwrap();
                                chars.next();
                            }
                            _ => break,
                        }
                    }
                    out.push(char::from_u32(n).unwrap());
                }
                other => panic!("unexpected escape \\{other}"),
            }
        }
        out
    }

    #[test]
    fn lua_string_plain() {
        assert_eq!(lua_string("kitty"), "\"kitty\"");
        assert_eq!(lua_string(""), "\"\"");
    }

    #[test]
    fn lua_string_quotes_and_backslashes() {
        assert_eq!(lua_string(r#"a"b\c"#), r#""a\"b\\c""#);
        assert_eq!(lua_string("it's"), "\"it's\"");
    }

    #[test]
    fn lua_string_control_followed_by_digit() {
        // Unpadded, "\x01" + "2" would be written `\12` and decode as '\x0c'.
        assert_eq!(lua_string("\x012"), "\"\\0012\"");
        assert_eq!(lua_string("\x1b[1m"), "\"\\027[1m\"");
        assert_eq!(lua_string("\0"), "\"\\000\"");
        assert_eq!(lua_string("\x7f9"), "\"\\1279\"");
    }

    #[test]
    fn lua_string_round_trips() {
        let samples = [
            "plain",
            "\x012\x02x\x1f9",
            "line\nbreak\r\ttab",
            "quote \" and \\ backslash",
            "unicode ✳ ünïcödé",
            "\x7f0\x00\x001",
            "cd '/tmp/a b' && exec foo --x=\"y\"",
        ];
        for s in samples {
            assert_eq!(lua_decode(&lua_string(s)), s, "round trip of {s:?}");
        }
        let all: String = (0u8..0x80).map(char::from).collect();
        assert_eq!(lua_decode(&lua_string(&all)), all);
    }

    #[test]
    fn exec_arg_with_and_without_rules() {
        assert_eq!(exec_arg("", "kitty"), "kitty");
        assert_eq!(
            exec_arg("workspace 3 silent; float", "kitty"),
            "[workspace 3 silent; float] kitty"
        );
    }

    #[test]
    fn dispatch_checks_result() {
        let lua = dispatch_lua("hl.dsp.exec_cmd(\"kitty\")");
        assert!(lua.starts_with("local r = hl.dispatch(hl.dsp.exec_cmd(\"kitty\"))"));
        assert!(lua.contains("r.ok == false then error("));
    }

    #[test]
    fn move_resolves_window_first() {
        let lua = move_silent_lua("0x55ff00", "special:magic");
        assert!(lua
            .starts_with("local w = hl.get_window(\"address:0x55ff00\") if w == nil then error("));
        assert!(lua.contains(
            "hl.dsp.window.move({ workspace = \"special:magic\", follow = false, window = w })"
        ));
    }

    #[test]
    fn side_split_respects_hyprland_float_minimum() {
        let ops = [crate::tiling::Op::Insert {
            win: 0,
            side_by_side: true,
            new_first: false,
            ratio: 1.0,
            near_pointer: false,
        }];
        let lua = tiling_lua(&["0xa1".to_string()], &ops, None, None, None);
        let value = lua.split_once("split_width_multiplier = ").unwrap().1;
        let mult: f64 = value.split(',').next().unwrap().parse().unwrap();
        assert!(mult >= f64::from(0.1_f32) && mult < 0.101);
    }

    #[test]
    fn split_ratio_stays_inside_hyprland_float_bounds() {
        for ratio in [0.1, 0.1000001, 1.8999999, 1.9] {
            let ops = [crate::tiling::Op::Insert {
                win: 0,
                side_by_side: false,
                new_first: false,
                ratio,
                near_pointer: false,
            }];
            let lua = tiling_lua(&["0xa1".to_string()], &ops, None, None, None);
            let value = lua.split_once("default_split_ratio = ").unwrap().1;
            let r: f64 = value.split_whitespace().next().unwrap().parse().unwrap();
            assert!((f64::from(0.1_f32)..=f64::from(1.9_f32)).contains(&r));
            assert_eq!(r as f32, ratio as f32);
        }
    }

    #[test]
    fn tiling_lua_resolves_overrides_and_restores() {
        use crate::tiling::{Op, Rect};
        let addrs = vec!["0xa1".to_string(), "0xb2".to_string()];
        let ops = [
            Op::Float(1),
            Op::Cover(1),
            Op::Insert {
                win: 1,
                side_by_side: false,
                new_first: true,
                ratio: 0.8,
                near_pointer: false,
            },
            Op::Resize {
                win: 0,
                dx: -12.5,
                dy: 0.0,
            },
        ];
        let hidden = tiling_lua(&addrs, &ops, None, None, None);
        assert!(
            !hidden.contains("get_cursor_pos"),
            "a hidden workspace does not depend on the pointer"
        );
        let lua = tiling_lua(
            &addrs,
            &ops,
            Some((960, 540)),
            Some(Rect::new(0.0, 0.0, 1920.0, 1080.0)),
            None,
        );
        assert!(lua.starts_with(
            "local c = hl.get_cursor_pos() if c == nil or math.floor(c.x) ~= 960 or math.floor(c.y) ~= 540 then error(\"pointer moved\", 0) end"
        ));
        // Windows resolved and options read before anything changes.
        let first_change = lua.find("S({").unwrap();
        assert!(
            lua.find("W[2] = hl.get_window(\"address:0xb2\") if W[2] == nil then error(")
                .unwrap()
                < first_change
        );
        assert!(lua.find("orig[k] = v").unwrap() < first_change);
        for k in TILING_OPTIONS {
            assert!(lua.contains(&format!("\"{k}\"")), "{k} is saved");
        }
        assert!(lua.contains("S({ use_active_for_splits = false, smart_split = false, preserve_split = true, split_bias = 0 })"));
        assert!(lua.contains(
            "D(hl.dsp.window.float({ action = \"enable\", window = W[2] })) floated[2] = true"
        ));
        assert!(lua.contains("D(hl.dsp.window.resize({ x = 1920, y = 1080, relative = false, window = W[2] })) D(hl.dsp.window.move({ x = 0, y = 0, relative = false, window = W[2] }))"));
        assert!(lua.contains("S({ use_active_for_splits = false, force_split = 1, split_width_multiplier = 3.0, default_split_ratio = 0.8 }) D(hl.dsp.window.float({ action = \"disable\", window = W[2] })) floated[2] = nil"));
        assert!(lua.contains(
            "D(hl.dsp.window.resize({ x = -12.5000, y = 0.0000, relative = true, window = W[1] }))"
        ));
        // Every exit restores: the ops run inside pcall, the floated windows
        // are put back, then the options are written back before any error.
        assert!(lua.contains("local ok, err = pcall(function() "));
        let tail = &lua[lua.rfind("end) if not ok then").unwrap()..];
        assert_eq!(
            tail,
            "end) if not ok then for i in pairs(floated) do pcall(function() hl.dispatch(hl.dsp.window.float({ action = \"disable\", window = W[i] })) end) end end local rok, rerr = pcall(S, orig) if not ok then error(err, 0) end if not rok then error(\"restoring the dwindle settings failed: \" .. tostring(rerr), 0) end"
        );
        let failing = tiling_lua(&addrs, &ops, None, None, Some(2));
        assert!(failing.contains("floated[2] = true D(hl.dsp.window.resize({ x = 1, y = 1, relative = false, window = W[2] })) D(hl.dsp.window.move({ x = 0, y = 0, relative = false, window = W[2] })) error(\"injected failure\", 0) S({ use_active_for_splits"));
        assert!(run_tiling(&["main".to_string()], &ops, None, None).is_err());
    }

    #[test]
    fn option_values() {
        let v = |s: &str| option_value_num(&serde_json::from_str(s).unwrap());
        assert_eq!(
            v(r#"{"option": "dwindle:force_split", "int": 2, "set": true}"#),
            Some(2.0)
        );
        assert_eq!(
            v(r#"{"option": "dwindle:preserve_split", "bool": true, "set": true}"#),
            Some(1.0)
        );
        assert_eq!(
            v(r#"{"option": "x", "float": 1.000000, "set": false}"#),
            Some(1.0)
        );
        assert_eq!(
            v(r#"{"option": "general:gaps_in", "css": "2 3 4 5", "set": true}"#),
            Some(2.0)
        );
        assert_eq!(v(r#"{"option": "general:layout", "str": "dwindle"}"#), None);
    }

    #[test]
    fn regex_quote_escapes_ascii_punctuation_only() {
        assert_eq!(regex_quote("chromium"), "chromium");
        assert_eq!(regex_quote("Alacritty_2"), "Alacritty_2");
        assert_eq!(
            regex_quote("chrome-x.com__-Default"),
            r"chrome\-x\.com__\-Default"
        );
        assert_eq!(
            regex_quote("a.c(1)+[a]{2}|*?$^ \\/"),
            r"a\.c\(1\)\+\[a\]\{2\}\|\*\?\$\^\ \\\/"
        );
        // RE2 refuses a backslash before a non-ASCII character.
        assert_eq!(regex_quote("ünï ✳"), "ünï\\ ✳");
        assert_eq!(regex_quote("a\0b"), "a\\x00b");
        assert_eq!(regex_quote(""), "");
    }

    #[test]
    fn window_rule_spec() {
        let fields = [
            (
                "workspace",
                RuleValue::Str("name:my \"notes\" silent".into()),
            ),
            ("float", RuleValue::On),
            ("size", RuleValue::Str("640 480".into())),
        ];
        assert_eq!(
            window_rule_lua("encore-handoff-0-x", "initial_class", r"^a\.b$", &fields),
            r#"hl.window_rule({ name = "encore-handoff-0-x", enabled = true, match = { initial_class = "^a\\.b$" }, workspace = "name:my \"notes\" silent", float = true, size = "640 480" })"#
        );
        assert_eq!(
            rule_disable_lua("encore-handoff-0-x"),
            r#"hl.window_rule({ name = "encore-handoff-0-x", enabled = false })"#
        );
    }

    #[test]
    fn temp_rule_expires_unless_reinstalled() {
        let fields = [("workspace", RuleValue::Str("2 silent".into()))];
        let lua = temp_rule_install_lua(
            "r",
            "initial_class",
            "^x$",
            &fields,
            std::time::Duration::from_secs(30),
        );
        assert_eq!(
            lua,
            "encore_temp_rules = encore_temp_rules or {} \
             local g = (encore_temp_rules[\"r\"] or 0) + 1 encore_temp_rules[\"r\"] = g \
             hl.window_rule({ name = \"r\", enabled = true, match = { initial_class = \"^x$\" }, workspace = \"2 silent\" }) \
             hl.timer(function() if encore_temp_rules[\"r\"] == g then \
             hl.window_rule({ name = \"r\", enabled = false }) end end, { type = \"oneshot\", timeout = 30000 })"
        );
        // A zero expiry still makes a valid timer.
        assert!(
            temp_rule_install_lua("r", "class", "^x$", &[], std::time::Duration::ZERO)
                .contains("timeout = 1 }")
        );
    }

    #[test]
    fn move_rejects_bad_address() {
        assert!(move_to_workspace_silent("main", "1").is_err());
        assert!(move_to_workspace_silent("0xzz", "1").is_err());
        assert!(close_window("bad").is_err());
        assert!(group_windows(&["0x1".into(), "bad".into()]).is_err());
    }

    #[test]
    fn close_and_group_lua_builders() {
        let c = close_window_lua("0x1a2b");
        assert!(c.contains("hl.get_window(\"address:0x1a2b\")"));
        assert!(c.contains("hl.dsp.window.close({ window = w })"));

        let g = group_windows_lua(&["0x1".into(), "0x2".into()]);
        assert!(g.contains("hl.dsp.group.toggle()"));
        assert!(g.contains("into_group = dir"));
        assert!(g.contains("hl.dsp.group.active({ index = 1 })"));

        let mw = move_workspace_to_monitor_lua("11", "DP-2");
        assert!(mw.contains("hl.dsp.workspace.move({ workspace = \"11\", monitor = \"DP-2\" })"));
    }

    #[test]
    fn monitor_special_workspace_without_id() {
        // Hyprland 0.57+ omits `id` from `specialWorkspace` when none is shown.
        let json = r#"{
            "id": 0,
            "name": "eDP-1",
            "width": 2400,
            "height": 1600,
            "x": 0,
            "y": 0,
            "scale": 1.6,
            "transform": 0,
            "activeWorkspace": { "address": "2", "id": 2, "type": "normal", "name": "2" },
            "specialWorkspace": { "address": "", "type": "", "name": "" },
            "focused": true
        }"#;
        let m: Monitor = serde_json::from_str(json).unwrap();
        assert_eq!(m.active_workspace.id, 2);
        assert_eq!(m.special_workspace.id, 0);
        assert_eq!(m.special_workspace.name, "");
    }

    #[test]
    fn apply_window_state_is_symmetric_for_tiled_and_floating() {
        let tiled = apply_window_state_lua("0xabc", "2", false, None, None, false, false, 0);
        assert!(tiled.contains("hl.dsp.window.fullscreen({ mode = \"maximized\", action = \"unset\""));
        assert!(tiled.contains("hl.dsp.window.pin({ action = \"disable\""));
        assert!(tiled.contains("hl.dsp.window.float({ action = \"disable\""));
        // Unpin must happen before unfloat.
        assert!(tiled.find("window.pin").unwrap() < tiled.find("window.float").unwrap());

        let floating = apply_window_state_lua(
            "0xabc",
            "3",
            true,
            Some((900, 600)),
            Some((120, 80)),
            false,
            true,
            1,
        );
        assert!(floating.contains("hl.dsp.window.float({ action = \"enable\""));
        assert!(floating.contains("hl.dsp.window.resize({ x = 900, y = 600"));
        assert!(floating.contains("hl.dsp.window.move({ x = 120, y = 80"));
        assert!(floating.contains("hl.dsp.window.pin({ action = \"enable\""));
        assert!(floating.contains("hl.dsp.window.fullscreen({ mode = \"maximized\", action = \"set\""));
    }

    #[test]
    fn parse_stable_id_and_client_deserialization() {
        assert_eq!(parse_stable_id("18000031"), Some(0x1800_0031));
        assert_eq!(parse_stable_id("0x18000031"), Some(0x1800_0031));
        assert_eq!(parse_stable_id("0X1a"), Some(0x1a));
        assert_eq!(parse_stable_id("  a "), Some(0xa));
        assert_eq!(parse_stable_id(""), None);
        assert_eq!(parse_stable_id("xyz"), None);
        assert!(parse_stable_id("9").unwrap() < parse_stable_id("a").unwrap());
        assert!(parse_stable_id("a").unwrap() < parse_stable_id("10").unwrap());

        let with_sid = r#"{
            "address": "0x1",
            "at": [0, 0],
            "size": [100, 100],
            "workspace": { "id": 1, "name": "1" },
            "monitor": 0,
            "pid": 42,
            "stableId": "18000031"
        }"#;
        let c: Client = serde_json::from_str(with_sid).unwrap();
        assert_eq!(c.stable_id, "18000031");

        // Older Hyprland (< 0.57) omits `stableId`.
        let without_sid = r#"{
            "address": "0x1",
            "at": [0, 0],
            "size": [100, 100],
            "workspace": { "id": 1, "name": "1" },
            "monitor": 0,
            "pid": 42
        }"#;
        let c_old: Client = serde_json::from_str(without_sid).unwrap();
        assert_eq!(c_old.stable_id, "");
    }
}
