// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright 2026 Bogdan Shapovalov and the Fury authors

//! Driving the page of an open profile: go to an address, read what is there,
//! click, type, press keys, scroll, attach files, take a picture.
//!
//! This is what an assistant connected over MCP needs to do the thing people
//! actually ask it for -- "open the profiles tagged warm, check the inbox,
//! close them" -- and it is the part competitors sell as an "AI agent" running
//! on their servers. Here it runs on the operator's machine, against a browser
//! started with the debugging port on loopback (`profile.launch` with `cdp`).
//!
//! Same discipline as warm.rs: `Runtime.enable` is never called, and scripts
//! run in an isolated world rather than the page's own, so a page cannot see
//! our functions, our globals or our stack frames. The DOM is shared, which is
//! all reading and clicking need. Clicks are real input events at the
//! element's position, not `element.click()`, which a page can tell apart.

use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::cookies::Cdp;

/// How much page text one read returns unless asked for more. A long article
/// is hundreds of kilobytes, and the model on the other end pays for each one.
const DEFAULT_TEXT: usize = 8000;
const MAX_TEXT: usize = 100_000;
/// Interactive elements listed per read. A results page can have thousands of
/// links; the first ones in document order are the ones a person would see.
const MAX_ELEMENTS: usize = 200;

/// The elements a person could act on, in document order. One expression for
/// both reading and clicking, so index N means the same element in both.
///
/// It walks into open shadow roots. A web app built from components (YouTube
/// Studio's settings, 28.11.2026) keeps its radio buttons and drop-downs
/// inside them, where `document.querySelectorAll` does not look: the
/// checkboxes of the same tab were listed, the three radio buttons beside them
/// were not, and the only way left to answer was a click nobody could aim.
/// A shadow root's contents are listed right after its host, which is where a
/// person sees them. Closed roots stay closed: nothing here can reach them.
///
/// Roles beyond buttons and links are the ones a form is made of: radio,
/// switch, combobox, listbox, option, slider and the like. Each comes back
/// with its state (`checked`, `selected`, `expanded`), so an assistant can
/// tell whether a click did what it meant without a screenshot.
///
/// `[aria-checked]` with no role is there because a state is a control: an
/// element that says whether it is checked can be checked, whatever its role
/// says. YouTube Studio's "I understand that deleting is permanent" box was
/// reached with Tab and Space and was in no list (28.11.2026).
const ELEMENTS: &str = r#"(() => {
  const sel = 'a[href], button, input:not([type=hidden]), textarea, select, summary, [role=button], [role=link], [role=tab], [role=menuitem], [role=menuitemradio], [role=menuitemcheckbox], [role=checkbox], [role=radio], [role=switch], [role=combobox], [role=listbox], [role=option], [role=slider], [role=spinbutton], [role=textbox], [role=searchbox], [role=treeitem], [aria-checked], [contenteditable=""], [contenteditable=true]';
  const found = [];
  const visit = root => {
    for (const e of root.querySelectorAll('*')) {
      if (e.matches(sel)) found.push(e);
      if (e.shadowRoot) visit(e.shadowRoot);
    }
  };
  visit(document);
  return found.filter(e => {
    const r = e.getBoundingClientRect();
    if (r.width === 0 && r.height === 0) return false;
    const s = getComputedStyle(e);
    return s.visibility !== 'hidden' && s.display !== 'none';
  });
})()"#;

/// File inputs, hidden ones included, in the same order across calls. They
/// get a list of their own rather than numbers among ELEMENTS: an upload
/// button is usually a styled element over an `<input type=file>` that is
/// `display: none`, so the input cannot be clicked, only given files.
const FILE_INPUTS: &str = r#"(() => {
  const found = [];
  const visit = root => {
    for (const e of root.querySelectorAll('*')) {
      if (e.tagName === 'INPUT' && e.type === 'file') found.push(e);
      if (e.shadowRoot) visit(e.shadowRoot);
    }
  };
  visit(document);
  return found;
})()"#;

/// The element that has the keyboard, through shadow roots: inside a
/// component `document.activeElement` is the component, not its field.
const FOCUSED: &str = r#"(() => {
  let a = document.activeElement;
  while (a && a.shadowRoot && a.shadowRoot.activeElement) a = a.shadowRoot.activeElement;
  return a;
})()"#;

/// `background`: the profile was started with MCP's background start, so its
/// window is not the active one and the page knows it — document.hasFocus() is
/// false and focus moved away. Clicks and keystrokes arriving at a page that
/// has no focus are not something a person can produce, so for as long as this
/// session is attached Chrome is told to treat the page as focused
/// (Emulation.setFocusEmulationEnabled, upstream's own answer for driving
/// windows that are not in front). It ends with the detach below, and the page
/// sees a focus/blur pair around the action, as it would around somebody
/// switching to the window, doing one thing and switching back.
pub async fn dispatch(method: &str, ws: &str, params: &Value, background: bool) -> anyhow::Result<Value> {
    let mut page = Page::attach(ws).await?;
    if background {
        // Not fatal: without it the action still happens, only from a page
        // that thinks it is unfocused.
        if let Err(e) = page.call("Emulation.setFocusEmulationEnabled", json!({ "enabled": true })).await {
            tracing::warn!(error = format!("{e:#}"), "could not give the background page focus");
        }
    }
    let out = match method {
        "page.navigate" => {
            let url = params.get("url").and_then(Value::as_str).unwrap_or_default();
            page.navigate(url).await
        }
        "page.read" => {
            let max = params
                .get("max_chars")
                .and_then(Value::as_u64)
                .map(|n| (n as usize).min(MAX_TEXT))
                .unwrap_or(DEFAULT_TEXT);
            let within = params.get("within").and_then(Value::as_u64).map(|n| n as usize);
            let dialog = params.get("dialog").and_then(Value::as_bool).unwrap_or(false);
            if dialog && within.is_some() {
                anyhow::bail!("within names an element and dialog the open dialog; give one of the two");
            }
            let filter = params.get("filter").and_then(Value::as_str).map(str::trim).filter(|f| !f.is_empty());
            page.read(max, within, dialog, filter).await
        }
        "page.click" => {
            let button = button_name(params)?;
            let count = click_count(params);
            let modifiers = modifier_bits(params);
            match point(params)? {
                Some((x, y)) => page.click_point(x, y, button, count, modifiers).await,
                None => page.click(element(params)?, button, count, modifiers).await,
            }
        }
        "page.hover" => {
            page.hover(
                params.get("element").and_then(Value::as_u64).map(|n| n as usize),
                point(params)?,
            )
            .await
        }
        "page.wait" => page.wait(params).await,
        "page.history" => {
            let action = params.get("action").and_then(Value::as_str).unwrap_or("");
            page.history(action).await
        }
        "page.select" => {
            let value = params.get("value").cloned().unwrap_or(Value::Null);
            let by = params.get("by").and_then(Value::as_str).unwrap_or("value");
            page.select(element(params)?, by, &value).await
        }
        "page.type" => {
            let text = params.get("text").and_then(Value::as_str).unwrap_or_default();
            let target = params.get("element").and_then(Value::as_u64).map(|n| n as usize);
            let submit = params.get("submit").and_then(Value::as_bool).unwrap_or(false);
            let replace = params.get("replace").and_then(Value::as_bool).unwrap_or(false);
            page.type_text(target, text, submit, replace).await
        }
        "page.press" => {
            let combo = params.get("key").and_then(Value::as_str).unwrap_or_default();
            let chord = Chord::parse(combo)?;
            let times = params.get("times").and_then(Value::as_u64).unwrap_or(1).clamp(1, 50) as usize;
            page.press(&chord, times).await
        }
        "page.scroll" => {
            let dx = params.get("dx").and_then(Value::as_f64).unwrap_or(0.0);
            let dy = params.get("dy").and_then(Value::as_f64);
            let target = params.get("element").and_then(Value::as_u64).map(|n| n as usize);
            page.scroll(target, point(params)?, dx, dy).await
        }
        "page.upload" => {
            let files = upload_paths(params)?;
            let input = params.get("input").and_then(Value::as_u64).map(|n| n as usize);
            let opener = match (point(params)?, params.get("element").and_then(Value::as_u64)) {
                (Some(_), Some(_)) => anyhow::bail!("give the button that opens the file dialog as element or as x,y, not both"),
                (Some((x, y)), None) => Some(Opener::Point(x, y)),
                (None, Some(n)) => Some(Opener::Element(n as usize)),
                (None, None) => None,
            };
            match opener {
                Some(_) if input.is_some() => anyhow::bail!("input names a file input and element or x,y a button that opens one; give one of the two"),
                Some(opener) => page.upload_through(opener, &files).await,
                None => page.upload(input, &files).await,
            }
        }
        "page.screenshot" => {
            let full = params.get("full_page").and_then(Value::as_bool).unwrap_or(false);
            page.screenshot(full).await
        }
        other => anyhow::bail!("no page method {other:?}"),
    };
    page.detach().await;
    out
}

fn button_name(params: &Value) -> anyhow::Result<&'static str> {
    match params.get("button").and_then(Value::as_str).unwrap_or("left") {
        "left" => Ok("left"),
        "right" => Ok("right"),
        "middle" => Ok("middle"),
        other => anyhow::bail!("button must be left, right or middle, not {other:?}"),
    }
}

fn click_count(params: &Value) -> usize {
    params.get("click_count").and_then(Value::as_u64).unwrap_or(1).clamp(1, 3) as usize
}

fn button_mask(button: &str) -> i64 {
    match button {
        "right" => 2,
        "middle" => 4,
        _ => 1,
    }
}

/// Held modifier keys for a click, as CDP packs them: Alt 1, Ctrl 2, Meta 4, Shift 8.
fn modifier_bits(params: &Value) -> i64 {
    let list: Vec<&str> = match params.get("modifiers") {
        Some(Value::Array(a)) => a.iter().filter_map(Value::as_str).collect(),
        Some(Value::String(s)) => s.split(',').map(str::trim).collect(),
        _ => Vec::new(),
    };
    let mut bits = 0;
    for m in list {
        match m.to_ascii_lowercase().as_str() {
            "alt" => bits |= 1,
            "control" | "ctrl" => bits |= 2,
            "meta" | "cmd" | "command" => bits |= 4,
            "shift" => bits |= 8,
            _ => {}
        }
    }
    bits
}

fn element(params: &Value) -> anyhow::Result<usize> {
    params
        .get("element")
        .and_then(Value::as_u64)
        .map(|n| n as usize)
        .ok_or_else(|| anyhow::anyhow!("element: the number from read_page is required"))
}

/// `x` and `y` together, or neither. They are pixels of the picture
/// `screenshot` returns, which is taken at the page's own (CSS) size so that
/// a point in it is a point on the page with no arithmetic in between.
fn point(params: &Value) -> anyhow::Result<Option<(f64, f64)>> {
    match (params.get("x").and_then(Value::as_f64), params.get("y").and_then(Value::as_f64)) {
        (Some(x), Some(y)) if x >= 0.0 && y >= 0.0 => Ok(Some((x, y))),
        (Some(_), Some(_)) => anyhow::bail!("x and y cannot be negative"),
        (None, None) => Ok(None),
        _ => anyhow::bail!("x and y go together: both, or an element number instead"),
    }
}

/// One key, with the modifiers held while it is pressed: "Enter", "Tab",
/// "Shift+Tab", "ArrowDown", "Cmd+A".
#[derive(Debug, PartialEq)]
struct Chord {
    key: String,
    code: String,
    vk: u32,
    /// What the key types with these modifiers, if anything.
    text: String,
    /// CDP's bit mask: Alt 1, Ctrl 2, Meta 4, Shift 8.
    modifiers: u32,
    /// Editing commands the key stands for on macOS; see `press`.
    commands: Vec<&'static str>,
}

impl Chord {
    fn parse(combo: &str) -> anyhow::Result<Self> {
        let parts: Vec<&str> = combo.split('+').map(str::trim).filter(|p| !p.is_empty()).collect();
        let Some((name, mods)) = parts.split_last() else {
            anyhow::bail!("key is required, e.g. Enter, Tab, Escape, ArrowDown, Shift+Tab, Cmd+A")
        };
        let mut modifiers = 0;
        for m in mods {
            modifiers |= match m.to_ascii_lowercase().as_str() {
                "alt" | "option" | "opt" => 1,
                "ctrl" | "control" => 2,
                "cmd" | "command" | "meta" | "win" => 4,
                "shift" => 8,
                other => anyhow::bail!("{other:?} is not a modifier: use Shift, Ctrl, Alt or Cmd"),
            };
        }
        let shift = modifiers & 8 != 0;
        let typing = modifiers & (2 | 4) == 0;
        let named: Option<(&str, &str, u32, &str)> = match name.to_ascii_lowercase().as_str() {
            "enter" | "return" => Some(("Enter", "Enter", 13, "\r")),
            "tab" => Some(("Tab", "Tab", 9, "")),
            "escape" | "esc" => Some(("Escape", "Escape", 27, "")),
            "backspace" => Some(("Backspace", "Backspace", 8, "")),
            "delete" | "del" => Some(("Delete", "Delete", 46, "")),
            "space" => Some((" ", "Space", 32, " ")),
            "arrowup" | "up" => Some(("ArrowUp", "ArrowUp", 38, "")),
            "arrowdown" | "down" => Some(("ArrowDown", "ArrowDown", 40, "")),
            "arrowleft" | "left" => Some(("ArrowLeft", "ArrowLeft", 37, "")),
            "arrowright" | "right" => Some(("ArrowRight", "ArrowRight", 39, "")),
            "home" => Some(("Home", "Home", 36, "")),
            "end" => Some(("End", "End", 35, "")),
            "pageup" => Some(("PageUp", "PageUp", 33, "")),
            "pagedown" => Some(("PageDown", "PageDown", 34, "")),
            _ => None,
        };
        let (key, code, vk, text) = match named {
            Some((k, c, v, t)) => (k.to_string(), c.to_string(), v, if typing { t.to_string() } else { String::new() }),
            None => {
                let mut chars = name.chars();
                let (Some(c), None) = (chars.next(), chars.next()) else {
                    anyhow::bail!(
                        "{name:?} is not a key this knows: a letter, a digit, Enter, Tab, Escape, Backspace, \
                         Delete, Space, an arrow, Home, End, PageUp or PageDown"
                    )
                };
                if !c.is_ascii_alphanumeric() {
                    anyhow::bail!("{name:?}: only letters and digits are keys here; type other characters with type");
                }
                let upper = c.to_ascii_uppercase();
                let code = if c.is_ascii_digit() { format!("Digit{c}") } else { format!("Key{upper}") };
                let key = if shift { upper.to_string() } else { c.to_ascii_lowercase().to_string() };
                let text = if typing { key.clone() } else { String::new() };
                (key, code, upper as u32, text)
            }
        };
        // Chrome on macOS turns these key presses into editing only when the
        // event names the command: a bare Cmd+A reaches the page as a keydown
        // and selects nothing (measured on core 158, 28.11.2026: selection
        // 0..0 without, 0..11 of 11 with). A real keyboard goes through
        // AppKit, which adds them; CDP does not.
        let commands = if cfg!(target_os = "macos") && modifiers & 4 != 0 && modifiers & (1 | 2) == 0 {
            match (key.to_ascii_lowercase().as_str(), shift) {
                ("a", false) => vec!["selectAll"],
                ("c", false) => vec!["copy"],
                ("x", false) => vec!["cut"],
                ("v", false) => vec!["paste"],
                ("z", false) => vec!["undo"],
                ("z", true) => vec!["redo"],
                _ => vec![],
            }
        } else {
            vec![]
        };
        Ok(Self { key, code, vk, text, modifiers, commands })
    }
}

/// Files a page may be given, checked before the browser sees the path.
///
/// What an assistant asks to upload comes from a model, and a model can be
/// talked into things by the page it is reading. So the tool reaches only
/// what a person keeps as their own documents: files under the home folder,
/// never a hidden file or one inside a hidden folder (.ssh, .aws, .netrc,
/// ...), never under ~/Library on macOS or AppData on Windows (other
/// applications' data, browsers' cookies among it), and never Fury's own
/// directory. The path is
/// resolved first, so a link cannot point out of those bounds.
fn upload_paths(params: &Value) -> anyhow::Result<Vec<std::path::PathBuf>> {
    let mut raw: Vec<&str> = Vec::new();
    if let Some(p) = params.get("path").and_then(Value::as_str) {
        raw.push(p);
    }
    if let Some(list) = params.get("paths").and_then(Value::as_array) {
        raw.extend(list.iter().filter_map(Value::as_str));
    }
    if raw.is_empty() {
        anyhow::bail!("path is required: the full path of the file to upload");
    }
    let home = home_dir().ok_or_else(|| anyhow::anyhow!("cannot tell where the home folder is"))?;
    let home = home.canonicalize().unwrap_or(home);
    let fury = crate::paths::data_dir();
    let fury = fury.canonicalize().unwrap_or(fury);
    raw.iter().map(|p| allowed_upload(p, &home, &fury)).collect()
}

fn home_dir() -> Option<std::path::PathBuf> {
    let var = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    std::env::var_os(var).filter(|v| !v.is_empty()).map(std::path::PathBuf::from)
}

fn allowed_upload(
    path: &str,
    home: &std::path::Path,
    fury: &std::path::Path,
) -> anyhow::Result<std::path::PathBuf> {
    let given = std::path::Path::new(path.trim());
    if !given.is_absolute() {
        anyhow::bail!("{path:?}: give the full path of the file");
    }
    let real = given
        .canonicalize()
        .map_err(|e| anyhow::anyhow!("{path:?}: {e}"))?;
    if !real.is_file() {
        anyhow::bail!("{path:?} is not a file");
    }
    let Ok(rest) = real.strip_prefix(home) else {
        anyhow::bail!("{path:?}: only files in the home folder can be uploaded");
    };
    if real.starts_with(fury) {
        anyhow::bail!("{path:?}: Fury's own files cannot be uploaded");
    }
    let first = rest.components().next().map(|c| c.as_os_str().to_string_lossy().to_string()).unwrap_or_default();
    let refused_root = if cfg!(target_os = "macos") {
        first == "Library"
    } else if cfg!(windows) {
        first.eq_ignore_ascii_case("AppData")
    } else {
        false
    };
    // The file's own name counts too: the secrets kept straight in the home
    // folder are dot files, not folders (.netrc, .git-credentials, .pgpass,
    // .zsh_history), and a page could ask for one by name.
    let hidden = rest.components().any(|c| c.as_os_str().to_string_lossy().starts_with('.'));
    if refused_root || hidden {
        anyhow::bail!("{path:?}: hidden files and files in hidden or application folders cannot be uploaded");
    }
    Ok(real)
}

/// Accepts what a person would type in an address bar.
pub fn normalise(url: &str) -> anyhow::Result<String> {
    let url = url.trim();
    if url.is_empty() {
        anyhow::bail!("url is empty");
    }
    // A scheme is letters then a colon not followed by a port number:
    // "javascript:x" has one, "localhost:3000" does not.
    let has_scheme = url.contains("://")
        || url.split_once(':').is_some_and(|(head, rest)| {
            head.chars().next().is_some_and(|c| c.is_ascii_alphabetic())
                && head.chars().all(|c| c.is_ascii_alphanumeric() || "+.-".contains(c))
                && !rest.starts_with(|c: char| c.is_ascii_digit())
        });
    let full = if has_scheme { url.to_string() } else { format!("https://{url}") };
    // chrome:// and file:// reach the browser and the disk rather than a site,
    // and nothing an assistant was asked to do on the web needs either.
    let scheme = full.split(':').next().unwrap_or_default().to_ascii_lowercase();
    if !matches!(scheme.as_str(), "http" | "https" | "about") {
        anyhow::bail!("only http and https addresses can be opened, not {scheme}:");
    }
    Ok(full)
}

/// What opens a page's file dialog when clicked.
enum Opener {
    Element(usize),
    Point(f64, f64),
}

struct Page {
    cdp: Cdp,
    session: String,
    target: String,
}

/// Which attached tab to drive, given for each whether it is the visible
/// (active) tab of its window and whether that window has the keyboard focus;
/// `None` where the tab could not say. The visible tab of the focused window
/// wins, then the first visible tab, then the first tab (a minimised window
/// hides them all), else none at all.
fn pick_tab(facts: &[Option<(bool, bool)>]) -> Option<usize> {
    let visible = |f: &Option<(bool, bool)>| matches!(f, Some((true, _)));
    let focused = |f: &Option<(bool, bool)>| matches!(f, Some((true, true)));
    if let Some(i) = facts.iter().position(focused) {
        return Some(i);
    }
    if let Some(i) = facts.iter().position(visible) {
        return Some(i);
    }
    if facts.is_empty() {
        None
    } else {
        Some(0)
    }
}

/// Whether the attached tab is the visible one in its window and whether that
/// window has the focus, asked in a world of its own.
async fn tab_visibility(cdp: &mut Cdp, session: &str) -> anyhow::Result<(bool, bool)> {
    let tree = timed(cdp, Some(session), "Page.getFrameTree", json!({})).await?;
    let frame = tree
        .pointer("/frameTree/frame/id")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow::anyhow!("the tab has no main frame"))?;
    let world = timed(
        cdp,
        Some(session),
        "Page.createIsolatedWorld",
        json!({ "frameId": frame, "worldName": "fury", "grantUniveralAccess": false }),
    )
    .await?;
    let context = world
        .get("executionContextId")
        .and_then(Value::as_i64)
        .ok_or_else(|| anyhow::anyhow!("the tab refused a script context"))?;
    let r = timed(
        cdp,
        Some(session),
        "Runtime.evaluate",
        json!({
            "expression": "({ visible: document.visibilityState === 'visible', focused: document.hasFocus() })",
            "contextId": context,
            "returnByValue": true,
        }),
    )
    .await?;
    let value = r.pointer("/result/value").cloned().unwrap_or(Value::Null);
    Ok((
        value.get("visible").and_then(Value::as_bool).unwrap_or(false),
        value.get("focused").and_then(Value::as_bool).unwrap_or(false),
    ))
}

impl Page {
    /// The tab the person is looking at.
    ///
    /// Target.getTargets does not list tabs in the order they are shown or were
    /// last used: with several tabs open the first target listed can be a
    /// background tab while another is the one in front, so every page tool
    /// read, clicked on and screenshotted the wrong tab — and the screenshot's
    /// activateTarget switched the window back to it. What tells tabs apart is
    /// what each page itself knows: the active tab of a window reports
    /// document.visibilityState "visible" and every other tab "hidden"; among
    /// several visible tabs (one per window) the focused window's is the one
    /// that also has document.hasFocus(). Each candidate is attached and asked
    /// in a world of its own, as everywhere here. With no visible tab (a
    /// minimised window) the first page target is kept, as before.
    async fn attach(ws: &str) -> anyhow::Result<Self> {
        let mut cdp = Cdp::connect(ws).await?;
        let targets = timed(&mut cdp, None, "Target.getTargets", json!({})).await?;
        let candidates: Vec<String> = targets
            .get("targetInfos")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter(|t| {
                        t.get("type").and_then(Value::as_str) == Some("page")
                            && !t
                                .get("url")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .starts_with("devtools://")
                    })
                    .filter_map(|t| t.get("targetId").and_then(Value::as_str))
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        let mut attached: Vec<(String, String)> = Vec::new();
        for target in candidates {
            match timed(
                &mut cdp,
                None,
                "Target.attachToTarget",
                json!({ "targetId": target, "flatten": true }),
            )
            .await
            {
                Ok(reply) => {
                    if let Some(session) = reply.get("sessionId").and_then(Value::as_str) {
                        attached.push((target, session.to_string()));
                    }
                }
                Err(e) => tracing::debug!(
                    error = format!("{e:#}"),
                    "could not attach to a tab to ask whether it is the visible one"
                ),
            }
        }
        let mut facts: Vec<Option<(bool, bool)>> = Vec::with_capacity(attached.len());
        for (_, session) in &attached {
            facts.push(tab_visibility(&mut cdp, session).await.ok());
        }
        let chosen = pick_tab(&facts).ok_or_else(|| anyhow::anyhow!("the browser has no tab open"))?;
        for (i, (_, session)) in attached.iter().enumerate() {
            if i != chosen {
                let _ = timed(&mut cdp, None, "Target.detachFromTarget", json!({ "sessionId": session })).await;
            }
        }
        let (target, session) = attached
            .into_iter()
            .nth(chosen)
            .ok_or_else(|| anyhow::anyhow!("the browser has no tab open"))?;
        Ok(Self { cdp, session, target })
    }

    async fn detach(mut self) {
        let _ = timed(
            &mut self.cdp,
            None,
            "Target.detachFromTarget",
            json!({ "sessionId": self.session }),
        )
        .await;
    }

    async fn call(&mut self, method: &str, params: Value) -> anyhow::Result<Value> {
        timed(&mut self.cdp, Some(&self.session), method, params).await
    }

    /// A world of its own on the main frame, for one script. A fresh world per
    /// call: one made earlier dies with the document it was made for.
    async fn world(&mut self) -> anyhow::Result<i64> {
        let tree = self.call("Page.getFrameTree", json!({})).await?;
        let frame = tree
            .pointer("/frameTree/frame/id")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow::anyhow!("the tab has no main frame"))?
            .to_string();
        let world = self
            .call(
                "Page.createIsolatedWorld",
                json!({ "frameId": frame, "worldName": "fury", "grantUniveralAccess": false }),
            )
            .await?;
        world
            .get("executionContextId")
            .and_then(Value::as_i64)
            .ok_or_else(|| anyhow::anyhow!("the page refused a script context"))
    }

    /// A script's value, run in a world of its own.
    async fn eval(&mut self, expression: &str) -> anyhow::Result<Value> {
        let context = self.world().await?;
        let r = self
            .call(
                "Runtime.evaluate",
                json!({
                    "expression": expression,
                    "contextId": context,
                    "returnByValue": true,
                    "awaitPromise": true,
                }),
            )
            .await?;
        if let Some(e) = r.get("exceptionDetails") {
            let text = e
                .pointer("/exception/description")
                .or_else(|| e.get("text"))
                .and_then(Value::as_str)
                .unwrap_or("the script failed");
            // The description carries the script's stack after the message
            // ("at <anonymous>:29:29"): lines about our own script, of no use
            // to whoever reads why it failed.
            let text = text.lines().next().unwrap_or(text).trim_start_matches("Error: ");
            anyhow::bail!("{text}");
        }
        Ok(r.pointer("/result/value").cloned().unwrap_or(Value::Null))
    }

    async fn where_am_i(&mut self) -> Value {
        self.eval("({ url: location.href, title: document.title })")
            .await
            .unwrap_or_else(|_| json!({}))
    }

    async fn navigate(&mut self, url: &str) -> anyhow::Result<Value> {
        let url = normalise(url)?;
        let r = self.call("Page.navigate", json!({ "url": url })).await?;
        if let Some(e) = r.get("errorText").and_then(Value::as_str) {
            // net::ERR_PROXY_CONNECTION_FAILED and friends: the proxy, not the
            // site, and the assistant should say so rather than retry.
            anyhow::bail!("could not open {url}: {e}");
        }
        self.settle(Duration::from_secs(20)).await;
        Ok(self.where_am_i().await)
    }

    /// Until the document says it has loaded, or the time is up. A page that
    /// keeps a connection open never reaches "complete", and is still usable.
    async fn settle(&mut self, within: Duration) {
        let start = Instant::now();
        // The old document can still answer "complete" for a moment.
        tokio::time::sleep(Duration::from_millis(300)).await;
        while start.elapsed() < within {
            if let Ok(Value::String(s)) = self.eval("document.readyState").await {
                if s == "complete" {
                    return;
                }
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }

    /// `within`: only what is inside element N (a dialog, a panel), its text
    /// and its elements. `filter`: only elements whose label holds this text.
    /// Either way the numbers stay the page's own, so they work with click and
    /// type as they are. A web app's settings page lists fifty to seventy
    /// elements, and an assistant reads it again after every click.
    ///
    /// `dialog`: only what is inside the open dialog: of the visible ones
    /// with something in them, the one on top at its own centre. A dialog has no number of its own, since it
    /// is not something to click, so `within` could not name one; YouTube
    /// Studio's language dialog was read whole, 180 elements, to find one.
    async fn read(&mut self, max_chars: usize, within: Option<usize>, dialog: bool, filter: Option<&str>) -> anyhow::Result<Value> {
        let within = within.map_or("null".to_string(), |n| n.to_string());
        let filter = serde_json::to_string(&filter.map(str::to_lowercase))?;
        let script = format!(
            r#"(() => {{
  const els = {ELEMENTS};
  const within = {within};
  const filter = {filter};
  const topDialog = () => {{
    const found = [];
    const visit = root => {{ for (const e of root.querySelectorAll('*')) {{ if (e.matches('dialog[open], [role=dialog], [role=alertdialog], [aria-modal=true]')) found.push(e); if (e.shadowRoot) visit(e.shadowRoot); }} }};
    visit(document);
    // Shown and holding something: a component library can keep an empty
    // dialog shell on screen, sized, after the real one (YouTube Studio's
    // ytcp-dialog beside a language's dialog), and "the last one shown"
    // was that shell, read as empty.
    const shown = found.filter(e => {{ const r = e.getBoundingClientRect(); const s = getComputedStyle(e); return r.width > 0 && r.height > 0 && s.display !== 'none' && s.visibility !== 'hidden' && (e.innerText || '').trim() !== ''; }});
    // Of those, the one a click at its centre would reach: that is the one on
    // top, whatever the document order says.
    const reaches = e => {{
      const r = e.getBoundingClientRect(), x = r.left + r.width / 2, y = r.top + r.height / 2;
      let n = document.elementFromPoint(x, y);
      while (n && n.shadowRoot) {{ const m = n.shadowRoot.elementFromPoint(x, y); if (!m || m === n) break; n = m; }}
      for (; n; n = n.parentNode || n.host) if (n === e) return true;
      return false;
    }};
    const top = shown.filter(reaches);
    return top[top.length - 1] || shown[shown.length - 1] || null;
  }};
  const scope = {dialog} ? topDialog() : within === null ? null : els[within];
  if ({dialog} && !scope) throw new Error('no dialog is open on the page now');
  if (within !== null && !scope) throw new Error('there is no element ' + within + ' on the page now; read_page again, the page may have changed');
  const inside = (e, c) => {{ for (let n = e.parentNode || e.host; n; n = n.parentNode || n.host) if (n === c) return true; return false; }};
  const byId = e => {{ const ids = (e.getAttribute('aria-labelledby') || '').split(/\s+/).filter(Boolean); const root = e.getRootNode(); return ids.map(id => {{ const t = root.getElementById ? root.getElementById(id) : document.getElementById(id); return t ? t.innerText : ''; }}).join(' '); }};
  const label = e => (e.getAttribute('aria-label') || byId(e) || (e.labels && e.labels[0] && e.labels[0].innerText) || (e.tagName === 'SELECT' ? '' : e.innerText) || e.getAttribute('placeholder') || e.getAttribute('title') || e.getAttribute('name') || '').replace(/\s+/g, ' ').trim().slice(0, 100);
  const text = ((scope || document.body) ? (scope || document.body).innerText : '').replace(/\n{{3,}}/g, '\n\n');
  // A control with no name of its own, whose words are beside it: the box of
  // a checkbox component with the sentence next to it, in the host or in the
  // row. Those words come back as `near`, not as the label, because they are
  // what a person reads beside the control, not its name; three levels up at
  // most, and only text short enough to be about this one control.
  const near = e => {{
    let n = e;
    for (let i = 0; i < 3; i++) {{
      n = n.parentNode instanceof ShadowRoot ? n.parentNode.host : n.parentElement;
      if (!n) return '';
      const t = (n.innerText || '').replace(/\s+/g, ' ').trim();
      if (t) return t.length <= 200 ? t : '';
    }}
    return '';
  }};
  const words = e => {{ const l = label(e); return l ? [l, ''] : [l, near(e)]; }};
  const picked = els.map((e, i) => [e, i, words(e)]).filter(([e]) => !scope || inside(e, scope)).filter(([e, , w]) => !filter || (w[0] + ' ' + w[1] + ' ' + (e.href || '')).toLowerCase().includes(filter));
  const files = {FILE_INPUTS};
  const out = {{
    url: location.href,
    title: document.title,
    text: text.slice(0, {max_chars}),
    text_truncated: text.length > {max_chars},
    elements: picked.slice(0, {MAX_ELEMENTS}).map(([e, i, w]) => {{
      const o = {{ n: i, tag: e.tagName.toLowerCase(), label: w[0] }};
      if (w[1]) o.near = w[1];
      if (e.type && e.tagName !== 'BUTTON') o.type = e.type;
      if (e.getAttribute('role')) o.role = e.getAttribute('role');
      if (e.href) o.href = e.href;
      if (e.disabled || e.getAttribute('aria-disabled') === 'true') o.disabled = true;
      const checked = e.getAttribute('aria-checked');
      if (checked !== null) o.checked = checked === 'mixed' ? 'mixed' : checked === 'true';
      else if (e.type === 'checkbox' || e.type === 'radio') o.checked = e.checked;
      const selected = e.getAttribute('aria-selected');
      if (selected !== null) o.selected = selected === 'true';
      const expanded = e.getAttribute('aria-expanded');
      if (expanded !== null) o.expanded = expanded === 'true';
      if (e.tagName === 'SELECT') o.value = (e.selectedOptions[0] && e.selectedOptions[0].text || '').slice(0, 100);
      else if (e.tagName === 'TEXTAREA' || (e.tagName === 'INPUT' && !['checkbox', 'radio', 'button', 'submit', 'reset', 'file', 'image', 'range', 'color'].includes(e.type))) {{
        // A password's characters never leave: what is returned goes to a
        // model provider. Whether it is filled is enough to act on.
        if (e.type === 'password') o.filled = e.value.length > 0;
        else if (e.value) o.value = e.value.slice(0, 100);
      }}
      return o;
    }}),
    elements_total: picked.length,
  }};
  // An empty list on its own reads as "the page has none"; say what was asked
  // of which element, so a wrong number is seen as one.
  if (!picked.length && (scope || filter)) out.note = 'no element' + (filter ? ' whose label, nearby text or address contains "' + filter + '"' : '') + (scope ? ' inside ' + ({dialog} ? 'the dialog' : 'element ' + within) + ' (' + scope.tagName.toLowerCase() + (label(scope) ? ' "' + label(scope) + '"' : '') + ')' : '') + '; read_page with neither gives the numbers';
  if (files.length) out.file_inputs = files.map((e, i) => {{
    const o = {{ input: i, label: (e.getAttribute('aria-label') || (e.labels && e.labels[0] && e.labels[0].innerText) || e.getAttribute('name') || e.id || (e.getRootNode().host ? e.getRootNode().host.tagName.toLowerCase() : '')).trim().slice(0, 100) }};
    if (e.accept) o.accept = e.accept;
    if (e.multiple) o.multiple = true;
    return o;
  }});
  return out;
}})()"#
        );
        self.eval(&script).await
    }

    /// Where element N is, after bringing it into view.
    async fn locate(&mut self, n: usize) -> anyhow::Result<(f64, f64)> {
        let script = format!(
            r#"(() => {{
  const e = {ELEMENTS}[{n}];
  if (!e) return null;
  // Instant even where the page asks for smooth scrolling (YouTube Studio's
  // menu does): a smooth scroll has not moved yet when this returns, so the
  // point measured below would be where the element was, and the click lands
  // on whatever slides under it -- in the Studio, the menu item below.
  e.scrollIntoView({{ block: 'center', inline: 'center', behavior: 'instant' }});
  const r = e.getBoundingClientRect();
  return {{ x: r.left + r.width / 2, y: r.top + r.height / 2 }};
}})()"#
        );
        let at = self.eval(&script).await?;
        match (at.get("x").and_then(Value::as_f64), at.get("y").and_then(Value::as_f64)) {
            (Some(x), Some(y)) => Ok((x, y)),
            _ => anyhow::bail!(
                "there is no element {n} on the page now; read_page again, the page may have changed"
            ),
        }
    }

    async fn click_at(&mut self, x: f64, y: f64) -> anyhow::Result<()> {
        self.click_at_ex(x, y, "left", 1, 0).await
    }

    /// A click with the button, count and held modifiers the caller asked for.
    async fn click_at_ex(&mut self, x: f64, y: f64, button: &str, count: usize, modifiers: i64) -> anyhow::Result<()> {
        self.call("Input.dispatchMouseEvent", json!({ "type": "mouseMoved", "x": x, "y": y, "modifiers": modifiers }))
            .await?;
        for i in 1..=count {
            self.call("Input.dispatchMouseEvent", json!({
                "type": "mousePressed", "x": x, "y": y, "button": button,
                "buttons": button_mask(button), "clickCount": i, "modifiers": modifiers
            })).await?;
            self.call("Input.dispatchMouseEvent", json!({
                "type": "mouseReleased", "x": x, "y": y, "button": button,
                "buttons": 0, "clickCount": i, "modifiers": modifiers
            })).await?;
        }
        Ok(())
    }

    /// A click at a point of the screenshot, for what no read lists: a
    /// control drawn on a canvas, a component with no role, a spot on a map.
    async fn click_point(&mut self, x: f64, y: f64, button: &str, count: usize, modifiers: i64) -> anyhow::Result<Value> {
        self.inside_page(x, y).await?;
        self.click_at_ex(x, y, button, count, modifiers).await?;
        self.settle(Duration::from_secs(10)).await;
        Ok(self.where_am_i().await)
    }

    /// Moves the pointer over an element or a point and lets hover styles and
    /// tooltips appear; no button is pressed.
    async fn hover(&mut self, target: Option<usize>, at: Option<(f64, f64)>) -> anyhow::Result<Value> {
        let (x, y) = match (target, at) {
            (Some(n), _) => self.locate(n).await?,
            (None, Some(p)) => {
                self.inside_page(p.0, p.1).await?;
                p
            }
            _ => anyhow::bail!("hover needs element (the number from read_page) or x and y"),
        };
        self.call("Input.dispatchMouseEvent", json!({ "type": "mouseMoved", "x": x, "y": y }))
            .await?;
        tokio::time::sleep(Duration::from_millis(300)).await;
        let mut out = self.where_am_i().await;
        out["x"] = json!(x);
        out["y"] = json!(y);
        Ok(out)
    }

    /// A point of the screenshot is on the page as it is now.
    async fn inside_page(&mut self, x: f64, y: f64) -> anyhow::Result<()> {
        let (w, h) = self.viewport().await?;
        if x >= w || y >= h {
            anyhow::bail!("({x}, {y}) is outside the page, which is {w}x{h}: take a screenshot again");
        }
        Ok(())
    }

    /// The visible part of the page, in CSS pixels, and where it sits on the
    /// document. From the browser rather than from the page's `innerWidth`,
    /// which is the page's to report.
    async fn viewport_at(&mut self) -> anyhow::Result<(f64, f64, f64, f64)> {
        let m = self.call("Page.getLayoutMetrics", json!({})).await?;
        let v = m
            .get("cssVisualViewport")
            .ok_or_else(|| anyhow::anyhow!("the browser did not say how large the page is"))?;
        let f = |k: &str| v.get(k).and_then(Value::as_f64).unwrap_or(0.0);
        Ok((f("pageX"), f("pageY"), f("clientWidth"), f("clientHeight")))
    }

    async fn viewport(&mut self) -> anyhow::Result<(f64, f64)> {
        let (_, _, w, h) = self.viewport_at().await?;
        Ok((w, h))
    }

    async fn click(&mut self, n: usize, button: &str, count: usize, modifiers: i64) -> anyhow::Result<Value> {
        let (x, y) = self.locate(n).await?;
        self.click_at_ex(x, y, button, count, modifiers).await?;
        // A click that navigates needs the new page to exist before the next
        // read; one that does not costs a short wait.
        self.settle(Duration::from_secs(10)).await;
        Ok(self.where_am_i().await)
    }

    /// Text goes in at the caret, after what the field already holds, as a
    /// person typing would put it. `replace` selects what is there first, so
    /// the text takes its place, and with no text it empties the field. The
    /// selection is made by script on the field itself rather than with
    /// Cmd+A or Ctrl+A, which differ by platform and, on a page that does
    /// not hold the focus where expected, select the whole page instead.
    async fn type_text(&mut self, target: Option<usize>, text: &str, submit: bool, replace: bool) -> anyhow::Result<Value> {
        if let Some(n) = target {
            let (x, y) = self.locate(n).await?;
            self.click_at(x, y).await?;
            if !replace {
                // The click leaves the caret where it landed, in the middle of
                // a longer text, so "add to the field" would land wherever the
                // field's centre fell (the end-to-end test below caught it).
                // To the end, where a person adding to a field puts it.
                let to_end = format!(
                    r#"(() => {{
  const e = {FOCUSED};
  if (!e) return;
  if ((e.tagName === 'INPUT' || e.tagName === 'TEXTAREA') && typeof e.setSelectionRange === 'function') {{
    try {{ e.setSelectionRange(e.value.length, e.value.length); }} catch (_) {{}}
  }} else if (e.isContentEditable) {{
    const r = document.createRange(); r.selectNodeContents(e); r.collapse(false);
    const s = getSelection(); s.removeAllRanges(); s.addRange(r);
  }}
}})()"#
                );
                let _ = self.eval(&to_end).await;
            }
        }
        if replace {
            let script = format!(
                r#"(() => {{
  const e = {FOCUSED};
  if (!e || e === document.body) return 'nothing has the keyboard';
  if (typeof e.select === 'function' && (e.tagName === 'INPUT' || e.tagName === 'TEXTAREA')) {{ e.select(); return ''; }}
  if (e.isContentEditable) {{
    const r = document.createRange(); r.selectNodeContents(e);
    const s = getSelection(); s.removeAllRanges(); s.addRange(r); return '';
  }}
  return 'the focused element is not a text field';
}})()"#
            );
            if let Value::String(why) = self.eval(&script).await? {
                if !why.is_empty() {
                    anyhow::bail!("cannot replace: {why}. Pass the element number of the field");
                }
            }
            if text.is_empty() {
                self.key(&Chord::parse("Delete")?).await?;
            }
        }
        if !text.is_empty() {
            self.call("Input.insertText", json!({ "text": text })).await?;
        }
        if submit {
            self.key(&Chord::parse("Enter")?).await?;
            self.settle(Duration::from_secs(15)).await;
        }
        Ok(self.where_am_i().await)
    }

    /// One press and release, as the keyboard sends it.
    async fn key(&mut self, chord: &Chord) -> anyhow::Result<()> {
        let mut down = json!({
            "type": if chord.text.is_empty() { "rawKeyDown" } else { "keyDown" },
            "key": chord.key, "code": chord.code, "modifiers": chord.modifiers,
            "windowsVirtualKeyCode": chord.vk, "nativeVirtualKeyCode": chord.vk,
        });
        if !chord.text.is_empty() {
            down["text"] = json!(chord.text);
            down["unmodifiedText"] = json!(chord.text);
        }
        if !chord.commands.is_empty() {
            down["commands"] = json!(chord.commands);
        }
        self.call("Input.dispatchKeyEvent", down).await?;
        self.call(
            "Input.dispatchKeyEvent",
            json!({
                "type": "keyUp", "key": chord.key, "code": chord.code, "modifiers": chord.modifiers,
                "windowsVirtualKeyCode": chord.vk, "nativeVirtualKeyCode": chord.vk,
            }),
        )
        .await?;
        Ok(())
    }

    /// Keys go to whatever has the focus, the way a keyboard's do. A pause
    /// between repeats, because ten ArrowDowns in one frame is not a hand.
    async fn press(&mut self, chord: &Chord, times: usize) -> anyhow::Result<Value> {
        for i in 0..times {
            if i > 0 {
                tokio::time::sleep(Duration::from_millis(60)).await;
            }
            self.key(chord).await?;
        }
        if chord.key == "Enter" || chord.key == "Escape" || chord.key == "Tab" {
            self.settle(Duration::from_secs(10)).await;
        }
        let mut out = self.where_am_i().await;
        let focus = format!(
            r#"(() => {{ const e = {FOCUSED}; return e && e !== document.body ? (e.getAttribute('aria-label') || e.innerText || e.getAttribute('name') || e.tagName.toLowerCase()).replace(/\s+/g, ' ').trim().slice(0, 100) : null; }})()"#
        );
        out["focused"] = self.eval(&focus).await.unwrap_or(Value::Null);
        Ok(out)
    }

    /// A turn of the mouse wheel over element N, over a point of the
    /// screenshot, or over the middle of the page. The wheel scrolls whatever
    /// is under it, so a panel with its own scroll bar scrolls without the
    /// page moving (measured: 400 px down inside the panel, page at 0).
    /// `moved` says whether anything did, so the end of a list is visible.
    async fn scroll(&mut self, target: Option<usize>, at: Option<(f64, f64)>, dx: f64, dy: Option<f64>) -> anyhow::Result<Value> {
        let (w, h) = self.viewport().await?;
        let (x, y) = match (target, at) {
            (Some(n), _) => self.locate(n).await?,
            (None, Some(p)) => p,
            (None, None) => (w / 2.0, h / 2.0),
        };
        // Most of a screen, so the last lines of the old view are still in
        // the new one, as a person scrolls to keep their place.
        let dy = dy.unwrap_or(h * 0.8);
        let state = format!(
            r#"(() => {{
  let e = document.elementFromPoint({x}, {y});
  while (e && e.shadowRoot && e.shadowRoot.elementFromPoint({x}, {y}) && e.shadowRoot.elementFromPoint({x}, {y}) !== e) e = e.shadowRoot.elementFromPoint({x}, {y});
  let sum = scrollX * 7 + scrollY;
  for (let n = e; n; n = n.parentNode || n.host) if (n.nodeType === 1) sum += n.scrollLeft * 7 + n.scrollTop;
  return sum;
}})()"#
        );
        let before = self.eval(&state).await.unwrap_or(Value::Null);
        self.call("Input.dispatchMouseEvent", json!({ "type": "mouseMoved", "x": x, "y": y })).await?;
        self.call(
            "Input.dispatchMouseEvent",
            json!({ "type": "mouseWheel", "x": x, "y": y, "deltaX": dx, "deltaY": dy }),
        )
        .await?;
        // Smooth scrolling takes a few frames to arrive.
        tokio::time::sleep(Duration::from_millis(500)).await;
        let after = self.eval(&state).await.unwrap_or(Value::Null);
        let mut out = self.where_am_i().await;
        out["moved"] = json!(before != after);
        Ok(out)
    }

    /// Files into file input `input` (from read_page's `file_inputs`), as a
    /// person choosing them in the system's dialog would: the page gets the
    /// files and its change event, no dialog opens, and the size is not
    /// limited by anything here (150 MB in 4 ms, measured 28.11.2026). Only
    /// paths `upload_paths` allowed reach this.
    async fn upload(&mut self, input: Option<usize>, files: &[std::path::PathBuf]) -> anyhow::Result<Value> {
        let count = self.eval(&format!("{FILE_INPUTS}.length")).await?.as_u64().unwrap_or(0) as usize;
        let n = match (input, count) {
            (_, 0) => anyhow::bail!("this page has no file input. Open the upload dialog first, then try again"),
            (Some(n), c) if n >= c => anyhow::bail!("there is no file input {n}; read_page lists {c} under file_inputs"),
            (Some(n), _) => n,
            (None, 1) => 0,
            (None, c) => anyhow::bail!("this page has {c} file inputs; say which with input (read_page lists them under file_inputs)"),
        };
        let multiple = self.eval(&format!("{FILE_INPUTS}[{n}].multiple")).await?.as_bool().unwrap_or(false);
        if files.len() > 1 && !multiple {
            anyhow::bail!("file input {n} takes one file, not {}", files.len());
        }
        let object = self.eval_object(&format!("{FILE_INPUTS}[{n}]")).await?;
        let paths: Vec<String> = files.iter().map(|p| p.to_string_lossy().to_string()).collect();
        let r = self
            .call("DOM.setFileInputFiles", json!({ "files": paths, "objectId": object }))
            .await;
        let _ = self.call("Runtime.releaseObject", json!({ "objectId": object })).await;
        r?;
        let mut out = self.where_am_i().await;
        out["uploaded"] = json!(paths);
        Ok(out)
    }

    /// Files through the page's own file dialog: click what opens it, catch
    /// the dialog before it is shown, and give the files to the input that
    /// asked. For a page whose input only exists, or only listens, from the
    /// moment its button is pressed. YouTube Studio's localized thumbnail
    /// ("Thumbnail: Add" in a language's dialog, 29.11.2026) took files put
    /// straight into its input, said nothing and showed nothing; through its
    /// button and the chooser it showed the picture and lit "Update".
    ///
    /// Page.enable is on for this call only: without it the chooser event
    /// never came (measured on core 158, in the test below). Runtime.enable,
    /// the one pages can notice, stays off as everywhere here. Interception
    /// is turned off again before returning, so a dialog the page opens
    /// later, for the person, opens as usual.
    async fn upload_through(&mut self, opener: Opener, files: &[std::path::PathBuf]) -> anyhow::Result<Value> {
        let (x, y) = match opener {
            Opener::Element(n) => self.locate(n).await?,
            Opener::Point(x, y) => {
                self.inside_page(x, y).await?;
                (x, y)
            }
        };
        self.cdp.keep("Page.fileChooserOpened");
        self.call("Page.enable", json!({})).await?;
        self.call("Page.setInterceptFileChooserDialog", json!({ "enabled": true })).await?;
        self.click_at(x, y).await?;
        let chooser = self.cdp.event(Some(&self.session), "Page.fileChooserOpened", Duration::from_secs(5)).await;
        let r = match chooser {
            None => Err(anyhow::anyhow!("the click opened no file dialog; read_page or a screenshot shows what it did")),
            Some(c) if files.len() > 1 && c.get("mode").and_then(Value::as_str) != Some("selectMultiple") => {
                Err(anyhow::anyhow!("this file dialog takes one file, not {}", files.len()))
            }
            Some(c) => {
                // Nobody picks a file in the system dialog within milliseconds
                // of the click, and the page sees how long it took: the files
                // came 2 ms after mousedown when given at once (measured on the
                // Windows box, 30.11.2026). A person's pick takes seconds.
                let pick = 1000 + (rand::random::<f64>() * 2000.0) as u64;
                tokio::time::sleep(Duration::from_millis(pick)).await;
                let paths: Vec<String> = files.iter().map(|p| p.to_string_lossy().to_string()).collect();
                self.call("DOM.setFileInputFiles", json!({ "files": paths, "backendNodeId": c.get("backendNodeId") }))
                    .await
                    .map(|_| paths)
            }
        };
        let _ = self.call("Page.setInterceptFileChooserDialog", json!({ "enabled": false })).await;
        let _ = self.call("Page.disable", json!({})).await;
        let paths = r?;
        // What the page does with the files, a preview or an upload, starts now.
        tokio::time::sleep(Duration::from_millis(500)).await;
        let mut out = self.where_am_i().await;
        out["uploaded"] = json!(paths);
        Ok(out)
    }

    /// The picture is taken at the page's CSS size, whatever the screen's
    /// pixel density: on a Retina display Chrome would otherwise return twice
    /// the width and height, and a point read off the picture would land at
    /// twice the distance when clicked. `clip.scale` multiplies the device
    /// scale (measured on core 158: at scale factor 2 a 1000x613 page comes
    /// back 2000x1226 unclipped and 1000x613 with scale 0.5), and the clip is
    /// in document coordinates, so it starts where the page is scrolled to.
    /// A quarter of the pixels is also a quarter of what the model pays for.
    async fn screenshot(&mut self, full_page: bool) -> anyhow::Result<Value> {
        // Bringing the tab forward first: a background tab paints nothing.
        // In a background start this switches the tab and nothing more: patch
        // 0305 keeps the window itself where it is (BrowserView::Activate).
        let _ = timed(&mut self.cdp, None, "Target.activateTarget", json!({ "targetId": self.target })).await;
        let (px, py, w, h) = self.viewport_at().await?;
        let (r, css_w, css_h) = if full_page {
            // Opt-in: the whole document from its top-left corner in CSS pixels.
            let m = self.call("Page.getLayoutMetrics", json!({})).await?;
            let cs = m.get("cssContentSize").or_else(|| m.get("contentSize"));
            let cw = cs.and_then(|c| c.get("width")).and_then(Value::as_f64).unwrap_or(w).max(1.0);
            let ch = cs.and_then(|c| c.get("height")).and_then(Value::as_f64).unwrap_or(h).max(1.0);
            let r = self
                .call(
                    "Page.captureScreenshot",
                    json!({ "format": "jpeg", "quality": 70, "captureBeyondViewport": true,
                            "clip": { "x": 0.0, "y": 0.0, "width": cw, "height": ch, "scale": 1.0 } }),
                )
                .await?;
            (r, cw, ch)
        } else {
            // The device scale, from the browser: a one-pixel clip comes back as
            // many pixels wide as the screen has per CSS pixel.
            let probe = self
                .call(
                    "Page.captureScreenshot",
                    json!({ "format": "png", "clip": { "x": px, "y": py, "width": 1, "height": 1, "scale": 1 } }),
                )
                .await
                .ok()
                .and_then(|r| r.get("data").and_then(Value::as_str).and_then(png_width));
            let scale = probe.map_or(1.0, |dpr| 1.0 / f64::from(dpr.max(1)));
            let r = self
                .call(
                    "Page.captureScreenshot",
                    json!({ "format": "jpeg", "quality": 70,
                            "clip": { "x": px, "y": py, "width": w, "height": h, "scale": scale } }),
                )
                .await?;
            (r, w, h)
        };
        let data = r
            .get("data")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow::anyhow!("the browser returned no picture"))?;
        let mut out = self.where_am_i().await;
        // The picture's own pixels, read from its header, so the numbers and
        // the image always agree (the CSS size can differ by the device scale).
        let (rw, rh) = image_dims(data).unwrap_or((css_w.round() as u32, css_h.round() as u32));
        out["width"] = json!(rw);
        out["height"] = json!(rh);
        out["full_page"] = json!(full_page);
        if full_page {
            out["css_width"] = json!(css_w.round());
            out["css_height"] = json!(css_h.round());
        }
        out["image"] = json!({ "mime": "image/jpeg", "data": data });
        Ok(out)
    }

    /// Wait for something on the page, polling in the script context of our own
    /// world; no event domain is switched on. Returns ok=false on timeout.
    async fn wait(&mut self, params: &Value) -> anyhow::Result<Value> {
        let text = params.get("text").and_then(Value::as_str).filter(|s| !s.is_empty());
        let text_gone = params.get("text_gone").and_then(Value::as_str).filter(|s| !s.is_empty());
        let url = params.get("url").and_then(Value::as_str).filter(|s| !s.is_empty());
        let func = params.get("fn").and_then(Value::as_str).filter(|s| !s.trim().is_empty());
        let load_state = params.get("load_state").and_then(Value::as_str).filter(|s| !s.is_empty());
        if text.is_none() && text_gone.is_none() && url.is_none() && func.is_none() && load_state.is_none() {
            anyhow::bail!("give at least one of text, text_gone, url, fn or load_state to wait for");
        }
        let timeout_ms = params.get("timeout_ms").and_then(Value::as_u64).unwrap_or(15000).clamp(100, 90000);
        let poll_ms = params.get("poll_ms").and_then(Value::as_u64).unwrap_or(250).clamp(50, 5000);
        let mut checks = String::new();
        if let Some(t) = text {
            checks.push_str(&format!(
                "if (!lower.includes({})) r.ok = false;\n",
                serde_json::to_string(&t.to_lowercase())?
            ));
        }
        if let Some(t) = text_gone {
            checks.push_str(&format!(
                "if (lower.includes({})) r.ok = false;\n",
                serde_json::to_string(&t.to_lowercase())?
            ));
        }
        if let Some(u) = url {
            if u.len() > 2 && u.starts_with('/') && u.ends_with('/') {
                checks.push_str(&format!(
                    "try {{ if (!(new RegExp({}, 'i')).test(location.href)) r.ok = false; }} catch (e) {{ r.ok = false; r.pattern_error = 'bad url pattern'; }}\n",
                    serde_json::to_string(&u[1..u.len() - 1])?
                ));
            } else {
                checks.push_str(&format!(
                    "if (!location.href.includes({})) r.ok = false;\n",
                    serde_json::to_string(u)?
                ));
            }
        }
        if let Some(ls) = load_state {
            let cond = match ls {
                "domcontentloaded" | "interactive" => "document.readyState !== 'loading'",
                "complete" => "document.readyState === 'complete'",
                other => anyhow::bail!("load_state must be domcontentloaded, interactive or complete, not {other:?}"),
            };
            checks.push_str(&format!("if (!({cond})) r.ok = false;\n"));
        }
        if let Some(f) = func {
            checks.push_str(&format!(
                "try {{ r.fn = !!({f}); if (!r.fn) r.ok = false; }} catch (e) {{ r.ok = false; r.fn_error = String(e); }}\n"
            ));
        }
        let expr = format!(
            r#"(() => {{
  const text = (document.body ? document.body.innerText : '');
  const lower = text.toLowerCase();
  const r = {{ ok: true, url: location.href, title: document.title, ready: document.readyState, excerpt: text.slice(-600) }};
  {checks}  return r;
}})()"#
        );
        let t0 = std::time::Instant::now();
        let mut last = Value::Null;
        loop {
            if let Ok(v) = self.eval(&expr).await {
                last = v;
                if last.get("ok").and_then(Value::as_bool) == Some(true) {
                    break;
                }
            }
            if t0.elapsed().as_millis() as u64 >= timeout_ms {
                break;
            }
            tokio::time::sleep(Duration::from_millis(poll_ms)).await;
        }
        let ok = last.get("ok").and_then(Value::as_bool) == Some(true);
        let mut out = json!({
            "ok": ok,
            "timeout": !ok,
            "elapsed_ms": t0.elapsed().as_millis() as u64,
            "url": last.get("url").cloned().unwrap_or(Value::Null),
            "title": last.get("title").cloned().unwrap_or(Value::Null),
            "ready": last.get("ready").cloned().unwrap_or(Value::Null),
        });
        if !ok {
            for k in ["excerpt", "fn_error", "pattern_error"] {
                if let Some(v) = last.get(k) {
                    out[k] = v.clone();
                }
            }
        }
        Ok(out)
    }

    /// Back, forward or reload, through the browser's own history list.
    async fn history(&mut self, action: &str) -> anyhow::Result<Value> {
        match action {
            "back" | "forward" => {
                let h = self.call("Page.getNavigationHistory", json!({})).await?;
                let idx = h.get("currentIndex").and_then(Value::as_i64).unwrap_or(0);
                let entries = h.get("entries").and_then(Value::as_array).cloned().unwrap_or_default();
                let want = if action == "back" { idx - 1 } else { idx + 1 };
                if want < 0 || want as usize >= entries.len() {
                    anyhow::bail!("there is no page to go {action} to");
                }
                let entry_id = entries[want as usize]
                    .get("id")
                    .and_then(Value::as_i64)
                    .ok_or_else(|| anyhow::anyhow!("the history entry has no id"))?;
                self.call("Page.navigateToHistoryEntry", json!({ "entryId": entry_id })).await?;
                self.settle(Duration::from_secs(10)).await;
                Ok(self.where_am_i().await)
            }
            "reload" => {
                self.call("Page.reload", json!({})).await?;
                self.settle(Duration::from_secs(10)).await;
                Ok(self.where_am_i().await)
            }
            other => anyhow::bail!("history action must be back, forward or reload, not {other:?}"),
        }
    }

    /// Choose an option in a native drop-down (select) by value, visible label
    /// or index, and let the page hear about it.
    async fn select(&mut self, n: usize, by: &str, value: &Value) -> anyhow::Result<Value> {
        let by = match by {
            "value" | "label" | "index" => by,
            other => anyhow::bail!("by must be value, label or index, not {other:?}"),
        };
        let val_json = if by == "index" {
            let k = value
                .as_u64()
                .or_else(|| value.as_str().and_then(|s| s.trim().parse::<u64>().ok()))
                .ok_or_else(|| anyhow::anyhow!("index must be a number"))?;
            json!(k).to_string()
        } else {
            let s = match value {
                Value::String(s) => s.clone(),
                Value::Number(num) => num.to_string(),
                _ => anyhow::bail!("value is required: the option's {by}"),
            };
            serde_json::to_string(&s)?
        };
        let by_json = serde_json::to_string(by)?;
        let script = format!(
            r#"(() => {{
  const e = {ELEMENTS}[{n}];
  if (!e) return {{ ok: false, error: "there is no element {n} on the page now; read_page again" }};
  if (e.tagName !== 'SELECT') return {{ ok: false, error: "element {n} is a <" + e.tagName.toLowerCase() + ">, not a drop-down (select)" }};
  const opts = Array.from(e.options);
  const by = {by_json};
  const val = {val_json};
  let k = -1;
  if (by === 'index') k = Number(val);
  else if (by === 'value') k = opts.findIndex(o => o.value === val);
  else {{
    k = opts.findIndex(o => (o.label || o.textContent || '').trim() === val);
    if (k < 0) {{ const lv = String(val).trim().toLowerCase(); k = opts.findIndex(o => (o.label || o.textContent || '').trim().toLowerCase() === lv); }}
  }}
  if (k < 0 || k >= opts.length) return {{ ok: false, error: "no option matches " + by + " " + JSON.stringify(val), options: opts.length }};
  e.selectedIndex = k;
  e.dispatchEvent(new Event('input', {{ bubbles: true }}));
  e.dispatchEvent(new Event('change', {{ bubbles: true }}));
  return {{ ok: true, index: e.selectedIndex, value: e.value, label: (e.options[k].label || e.options[k].textContent || '').trim(), options: opts.length, set_by: 'js' }};
}})()"#
        );
        let v = self.eval(&script).await?;
        if v.get("ok").and_then(Value::as_bool) != Some(true) {
            anyhow::bail!(
                "{}",
                v.get("error").and_then(Value::as_str).unwrap_or("could not choose that option")
            );
        }
        Ok(v)
    }

    /// A script's result as a handle rather than a value: an element, for a
    /// command that takes one.
    async fn eval_object(&mut self, expression: &str) -> anyhow::Result<String> {
        let context = self.world().await?;
        let r = self
            .call("Runtime.evaluate", json!({ "expression": expression, "contextId": context }))
            .await?;
        if r.get("exceptionDetails").is_some() {
            anyhow::bail!("the element could not be reached");
        }
        r.pointer("/result/objectId")
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| anyhow::anyhow!("the element is gone"))
    }
}

/// Width of a base64 PNG, from its header: the IHDR chunk is always first,
/// width at byte 16.
fn png_width(b64: &str) -> Option<u32> {
    use base64::Engine;
    let head = base64::engine::general_purpose::STANDARD.decode(b64.get(..32)?).ok()?;
    if head.get(..8)? != b"\x89PNG\r\n\x1a\n" || head.get(12..16)? != b"IHDR" {
        return None;
    }
    Some(u32::from_be_bytes(head.get(16..20)?.try_into().ok()?))
}

/// Pixel width and height of a base64 JPEG or PNG, read from its header.
fn image_dims(b64: &str) -> Option<(u32, u32)> {
    use base64::Engine;
    let take = (b64.len().min(16384) / 4) * 4;
    let b = base64::engine::general_purpose::STANDARD.decode(b64.get(..take)?).ok()?;
    if b.starts_with(b"\x89PNG\r\n\x1a\n") && b.get(12..16) == Some(b"IHDR") {
        let w = u32::from_be_bytes(b.get(16..20)?.try_into().ok()?);
        let h = u32::from_be_bytes(b.get(20..24)?.try_into().ok()?);
        return Some((w, h));
    }
    if b.starts_with(&[0xFF, 0xD8]) {
        let mut i = 2usize;
        while i + 9 < b.len() {
            if b[i] != 0xFF {
                i += 1;
                continue;
            }
            let marker = b[i + 1];
            if marker == 0xD8 || marker == 0x01 || (0xD0..=0xD7).contains(&marker) {
                i += 2;
                continue;
            }
            if marker == 0xDA || marker == 0xD9 {
                break;
            }
            let len = u16::from_be_bytes([b[i + 2], b[i + 3]]) as usize;
            if (0xC0..=0xCF).contains(&marker) && !matches!(marker, 0xC4 | 0xC8 | 0xCC) {
                let h = u16::from_be_bytes([b[i + 5], b[i + 6]]) as u32;
                let w = u16::from_be_bytes([b[i + 7], b[i + 8]]) as u32;
                return Some((w, h));
            }
            i += 2 + len.max(2);
        }
    }
    None
}

/// A CDP call that gives up rather than hangs; see warm.rs for the call that
/// taught this.
async fn timed(cdp: &mut Cdp, session: Option<&str>, method: &str, params: Value) -> anyhow::Result<Value> {
    match tokio::time::timeout(Duration::from_secs(20), cdp.call_in(session, method, params)).await {
        Ok(r) => r,
        Err(_) => anyhow::bail!("{method} timed out"),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        allowed_upload, button_mask, button_name, click_count, image_dims, modifier_bits, normalise, pick_tab,
        png_width, point, Chord,
    };
    use serde_json::json;

    #[test]
    fn addresses_are_taken_as_a_person_types_them() {
        assert_eq!(normalise("example.com").unwrap(), "https://example.com");
        assert_eq!(normalise(" http://a.b/c ").unwrap(), "http://a.b/c");
        assert_eq!(normalise("about:blank").unwrap(), "about:blank");
        assert_eq!(normalise("localhost:3000/x").unwrap(), "https://localhost:3000/x");
    }

    #[test]
    fn the_disk_and_the_browser_itself_are_not_sites() {
        assert!(normalise("file:///etc/passwd").is_err());
        assert!(normalise("chrome://settings").is_err());
        assert!(normalise("javascript:alert(1)").is_err());
        assert!(normalise("").is_err());
    }

    #[test]
    fn keys_are_named_as_a_keyboard_names_them() {
        let enter = Chord::parse("Enter").unwrap();
        assert_eq!((enter.key.as_str(), enter.vk, enter.text.as_str(), enter.modifiers), ("Enter", 13, "\r", 0));
        let back = Chord::parse("shift + tab").unwrap();
        assert_eq!((back.key.as_str(), back.modifiers, back.text.as_str()), ("Tab", 8, ""));
        let down = Chord::parse("Down").unwrap();
        assert_eq!(down.code, "ArrowDown");
        let a = Chord::parse("a").unwrap();
        assert_eq!((a.key.as_str(), a.code.as_str(), a.vk, a.text.as_str()), ("a", "KeyA", 65, "a"));
        let big = Chord::parse("Shift+a").unwrap();
        assert_eq!((big.key.as_str(), big.text.as_str()), ("A", "A"));
        let seven = Chord::parse("7").unwrap();
        assert_eq!((seven.code.as_str(), seven.vk), ("Digit7", 55));
    }

    #[test]
    fn a_shortcut_types_nothing_and_names_its_command_on_macos() {
        let all = Chord::parse("Cmd+A").unwrap();
        assert_eq!((all.modifiers, all.text.as_str()), (4, ""));
        assert_eq!(all.commands, if cfg!(target_os = "macos") { vec!["selectAll"] } else { vec![] });
        let redo = Chord::parse("Cmd+Shift+Z").unwrap();
        assert_eq!(redo.commands, if cfg!(target_os = "macos") { vec!["redo"] } else { vec![] });
        // Ctrl+A is not an editing shortcut on macOS; nothing to name there.
        assert!(Chord::parse("Ctrl+A").unwrap().commands.is_empty());
        assert_eq!(Chord::parse("Ctrl+A").unwrap().text, "");
    }

    #[test]
    fn what_is_not_a_key_says_so() {
        assert!(Chord::parse("").is_err());
        assert!(Chord::parse("Hyper+A").is_err());
        assert!(Chord::parse("F13").is_err());
        assert!(Chord::parse("@").is_err());
    }

    #[test]
    fn a_point_is_both_coordinates_or_none() {
        assert_eq!(point(&json!({ "x": 10, "y": 20.5 })).unwrap(), Some((10.0, 20.5)));
        assert_eq!(point(&json!({ "element": 3 })).unwrap(), None);
        assert!(point(&json!({ "x": 10 })).is_err());
        assert!(point(&json!({ "x": -1, "y": 5 })).is_err());
    }

    #[test]
    fn the_tab_a_person_is_looking_at_is_the_visible_one_not_the_first_listed() {
        // Several tabs open, one in front: Target.getTargets need not list the
        // tab in front first. Visibility is what tells them apart.
        let facts = [Some((false, false)), Some((false, false)), Some((true, false)), Some((false, false))];
        assert_eq!(pick_tab(&facts), Some(2));
        // Two windows: the focused window's tab wins over an earlier visible one.
        assert_eq!(pick_tab(&[Some((true, false)), Some((true, true))]), Some(1));
        // A minimised window hides every tab: the first listed, as before.
        assert_eq!(pick_tab(&[Some((false, false)), Some((false, false))]), Some(0));
        // A tab that could not answer is not visible.
        assert_eq!(pick_tab(&[None, Some((true, false))]), Some(1));
        assert_eq!(pick_tab(&[]), None);
    }

    #[test]
    fn a_png_says_how_wide_it_is() {
        // 2x1 PNG header: what a one-pixel clip returns at device scale 2.
        let png = [
            0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0, 0, 0, 13, b'I', b'H', b'D', b'R', 0, 0, 0, 2, 0, 0, 0,
            2, 8, 2, 0, 0, 0,
        ];
        use base64::Engine;
        let b64 = base64::engine::general_purpose::STANDARD.encode(png);
        assert_eq!(png_width(&b64), Some(2));
        assert_eq!(png_width("bm90IGEgcG5nIGF0IGFsbCwgbm90IGF0IGFsbA=="), None);
    }

    #[test]
    fn a_jpeg_says_how_wide_and_tall_it_is() {
        // Minimal JPEG header: SOI, APP0 (length 16), DQT, SOF0 100 wide by 300 tall, EOI.
        let mut jpg: Vec<u8> = vec![0xFF, 0xD8];
        jpg.extend_from_slice(&[0xFF, 0xE0, 0x00, 0x10, b'J', b'F', b'I', b'F', 0, 1, 1, 0, 0, 1, 0, 1, 0, 0]);
        jpg.extend_from_slice(&[0xFF, 0xDB, 0x00, 0x04, 0x00, 0x00]);
        jpg.extend_from_slice(&[0xFF, 0xC0, 0x00, 0x0B, 0x08, 0x01, 0x2C, 0x00, 0x64, 0x01, 0x01, 0x11, 0x00]);
        jpg.extend_from_slice(&[0xFF, 0xD9]);
        use base64::Engine;
        let b64 = base64::engine::general_purpose::STANDARD.encode(&jpg);
        assert_eq!(image_dims(&b64), Some((100, 300)));
        assert_eq!(image_dims("bm90IGFuIGltYWdl"), None);
    }

    #[test]
    fn click_options_map_to_mouse_bits() {
        assert_eq!(modifier_bits(&json!({ "modifiers": ["shift", "ctrl"] })), 10);
        assert_eq!(modifier_bits(&json!({ "modifiers": "Alt,Meta" })), 5);
        assert_eq!(modifier_bits(&json!({})), 0);
        assert_eq!(button_name(&json!({})).unwrap(), "left");
        assert_eq!(button_name(&json!({ "button": "right" })).unwrap(), "right");
        assert!(button_name(&json!({ "button": "side" })).is_err());
        assert_eq!(click_count(&json!({ "click_count": 9 })), 3);
        assert_eq!(button_mask("middle"), 4);
    }

    /// The bounds of an upload, on a scratch tree laid out like a home folder.
    #[test]
    fn uploads_reach_documents_and_nothing_else() {
        let root = std::env::temp_dir().join(format!("fury-upload-{}", std::process::id()));
        let home = root.join("home");
        let fury = home.join("FuryData");
        for d in ["Movies", ".ssh", "Projects/.git", "Library/Cookies", "AppData/Local", "FuryData"] {
            std::fs::create_dir_all(home.join(d)).unwrap();
        }
        for f in ["Movies/ep1.mp4", ".ssh/id_ed25519", "Projects/.git/config", "Library/Cookies/c.db",
                  "AppData/Local/x.db", "FuryData/fury.db", ".hidden-file.mp4", ".netrc",
                  "Movies/.git-credentials"] {
            std::fs::write(home.join(f), b"x").unwrap();
        }
        std::fs::write(root.join("outside.txt"), b"x").unwrap();
        let home = home.canonicalize().unwrap();
        let fury = fury.canonicalize().unwrap();
        let ok = |p: &str| allowed_upload(&home.join(p).to_string_lossy(), &home, &fury);

        assert!(ok("Movies/ep1.mp4").is_ok());
        // A dot file is refused like a hidden folder: ~/.netrc and
        // ~/.git-credentials sit straight in the home folder.
        assert!(ok(".hidden-file.mp4").is_err());
        assert!(ok(".netrc").is_err());
        assert!(ok("Movies/.git-credentials").is_err());
        assert!(ok(".ssh/id_ed25519").is_err());
        assert!(ok("Projects/.git/config").is_err());
        assert!(ok("FuryData/fury.db").is_err());
        assert_eq!(ok("Library/Cookies/c.db").is_err(), cfg!(target_os = "macos"));
        assert_eq!(ok("AppData/Local/x.db").is_err(), cfg!(windows));
        assert!(ok("Movies").is_err(), "a folder is not a file");
        assert!(ok("Movies/missing.mp4").is_err());
        assert!(allowed_upload(&root.join("outside.txt").to_string_lossy(), &home, &fury).is_err());
        assert!(allowed_upload("Movies/ep1.mp4", &home, &fury).is_err(), "relative");
        // Through ".." and through a link: resolved before it is judged.
        assert!(ok("Movies/../.ssh/id_ed25519").is_err());
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(home.join(".ssh/id_ed25519"), home.join("Movies/key.mp4")).unwrap();
            assert!(ok("Movies/key.mp4").is_err());
        }
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// The page tools against a real browser, on a page built like a web app's
    /// settings: radio buttons and a file input inside shadow roots, a panel
    /// with its own scroll bar, a field that already holds text.
    ///
    ///     FURY_TEST_CORE=".../Fury.app/Contents/MacOS/Fury" \
    ///         cargo test -p fury-agent page_tools_drive_a_real_page -- --ignored
    ///
    /// It starts the browser at device scale 2, as on a Retina display, so the
    /// screenshot's size and the clicks at its points are measured where they
    /// used to disagree. It writes one file under the home folder for the
    /// upload (uploads reach nothing else) and removes it.
    #[tokio::test]
    #[ignore = "needs a browser: FURY_TEST_CORE"]
    async fn page_tools_drive_a_real_page() {
        use super::dispatch;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let core = std::env::var("FURY_TEST_CORE").expect("FURY_TEST_CORE: path to a Chromium binary");
        const PAGE: &str = r##"<!doctype html><meta charset=utf-8><title>settings</title>
<style>body{margin:0;font:16px sans-serif} #panel{height:120px;overflow:auto;overscroll-behavior:contain;border:1px solid} #spacer{height:600px}</style>
<input id=name aria-label="Nome" value="Ray Charlie">
<input id=pw type=password aria-label="Senha" value="hunter2">
<x-radio-group></x-radio-group>
<div id=panel><div id=spacer>top</div><button id=deep>Acessar recursos</button></div>
<div id=dialog role=dialog><button>Cancelar</button><button>Salvar</button></div>
<nav id=nav style="height:200px;overflow:auto;scroll-behavior:smooth;border:1px solid"><div style="height:150px">menu</div><div role=button style="height:40px" onclick="document.body.dataset.opened='settings'">Configurações</div><div role=button style="height:40px" onclick="document.body.dataset.opened='feedback'">Enviar feedback</div><div style="height:300px"></div></nav>
<x-uploader></x-uploader>
<button id=thumb onclick="const i = document.createElement('input'); i.type = 'file'; i.accept = 'image/*'; i.onchange = () => { document.title = 'thumb ' + i.files[0].name; }; i.click();">Miniatura: Adicionar</button>
<div role=dialog id=danger><x-check>Entendo que a exclusão é permanente</x-check><div class=row><div tabindex=0 aria-checked=false style="width:16px;height:16px;border:1px solid" onclick="this.setAttribute('aria-checked','true')"></div><span>Também apagar os comentários</span></div></div>
<div role=dialog id=shell style="position:fixed;right:0;bottom:0;width:40px;height:40px;pointer-events:none"></div>
<script>
customElements.define('x-check', class extends HTMLElement { connectedCallback() {
  const r = this.attachShadow({ mode: 'open' });
  r.innerHTML = '<div role=checkbox aria-checked=false tabindex=0 style="display:inline-block;width:16px;height:16px;border:1px solid"></div><slot></slot>';
  const box = r.querySelector('div'); box.onclick = () => box.setAttribute('aria-checked', 'true');
}});
customElements.define('x-radio-group', class extends HTMLElement { connectedCallback() {
  const r = this.attachShadow({ mode: 'open' });
  r.innerHTML = ['Sim', 'Não', 'Revisar'].map((t, i) => `<x-r role=radio aria-checked=${i == 2} tabindex=0 style="display:block">${t}</x-r>`).join('');
  r.querySelectorAll('[role=radio]').forEach(e => e.onclick = () => { r.querySelectorAll('[role=radio]').forEach(o => o.setAttribute('aria-checked', 'false')); e.setAttribute('aria-checked', 'true'); });
}});
customElements.define('x-uploader', class extends HTMLElement { connectedCallback() {
  const r = this.attachShadow({ mode: 'open' });
  r.innerHTML = '<input type=file style="display:none" accept="video/*" aria-label="Vídeo"><span>arraste</span>';
  r.querySelector('input').onchange = e => { document.title = 'got ' + [...e.target.files].map(f => f.name + ':' + f.size).join(','); };
}});
document.addEventListener('keydown', e => { document.body.dataset.keys = (document.body.dataset.keys || '') + ' ' + e.key; });
</script>"##;

        // The page, from loopback, since only http(s) can be opened.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = [0u8; 2048];
                let _ = sock.read(&mut buf).await;
                let body = PAGE.as_bytes();
                let head = format!("HTTP/1.1 200 OK\r\ncontent-type: text/html; charset=utf-8\r\ncontent-length: {}\r\nconnection: close\r\n\r\n", body.len());
                let _ = sock.write_all(head.as_bytes()).await;
                let _ = sock.write_all(body).await;
            }
        });

        let dir = std::env::temp_dir().join(format!("fury-page-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut child = std::process::Command::new(&core)
            .arg(format!("--user-data-dir={}", dir.display()))
            // --use-mock-keychain: a scratch profile on macOS otherwise asks
            // the login keychain for "Fury Safe Storage", and every run of
            // this test puts a password prompt in front of whoever ran it.
            .args(["--remote-debugging-port=0", "--no-first-run", "--no-default-browser-check",
                   "--use-mock-keychain", "--password-store=basic",
                   "--force-device-scale-factor=2", "--window-size=1000,800", "about:blank"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let port_file = dir.join("DevToolsActivePort");
        let mut ws = None;
        for _ in 0..80 {
            if let Ok(t) = std::fs::read_to_string(&port_file) {
                let mut lines = t.lines();
                if let (Some(port), Some(path)) = (lines.next(), lines.next()) {
                    ws = Some(format!("ws://127.0.0.1:{port}{path}"));
                    break;
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        }
        let ws = ws.expect("the browser wrote no DevToolsActivePort");
        let home = super::home_dir().unwrap();
        let upload_dir = home.join(format!("fury-upload-test-{}", std::process::id()));
        std::fs::create_dir_all(&upload_dir).unwrap();
        let clip = upload_dir.join("clip.mp4");
        std::fs::write(&clip, vec![0u8; 20_000_000]).unwrap();

        let result = async {
            let go = |m: &'static str, p: serde_json::Value| {
                let ws = ws.clone();
                async move { dispatch(m, &ws, &p, false).await }
            };
            go("page.navigate", json!({ "url": url })).await?;

            let page = go("page.read", json!({})).await?;
            let els = page["elements"].as_array().unwrap().clone();
            let find = |label: &str| els.iter().find(|e| e["label"] == label).cloned().unwrap_or_else(|| panic!("{label} not listed: {els:?}"));
            // Inside a shadow root, with their state.
            assert_eq!(find("Revisar")["checked"], true);
            assert_eq!(find("Não")["checked"], false);
            assert_eq!(find("Nome")["value"], "Ray Charlie");
            // A password's characters never leave.
            assert_eq!(find("Senha")["filled"], true);
            assert!(!page.to_string().contains("hunter2"), "{page}");
            assert_eq!(page["file_inputs"][0]["accept"], "video/*");

            // within and filter keep the page's own numbers.
            let dialog = els.iter().position(|e| e["role"] == "dialog");
            assert!(dialog.is_none(), "a dialog is not something to act on");
            let salvar = find("Salvar")["n"].clone();
            let filtered = go("page.read", json!({ "filter": "salv" })).await?;
            assert_eq!(filtered["elements_total"], 1);
            assert_eq!(filtered["elements"][0]["n"], salvar);

            // The screenshot is at the page's size at device scale 2, and a
            // click at a point of it lands on what the picture shows there.
            let shot = go("page.screenshot", json!({})).await?;
            let width = shot["width"].as_f64().unwrap();
            // The page's own width, not a number: --window-size is in DIPs on
            // macOS and in device pixels on Windows, where a 1000 px window at
            // scale 2 is a page about 494 CSS px wide (box, 29.11.2026).
            let mut pg = super::Page::attach(&ws).await?;
            let css = pg.eval("document.documentElement.clientWidth").await?.as_f64().unwrap();
            pg.detach().await;
            assert!((width - css).abs() <= 1.0, "CSS width {css}, screenshot says {width}");
            // And the picture really is that many pixels wide, not twice that.
            let jpeg = {
                use base64::Engine;
                base64::engine::general_purpose::STANDARD.decode(shot["image"]["data"].as_str().unwrap()).unwrap()
            };
            let sof = jpeg.windows(2).position(|w| w[0] == 0xFF && (0xC0..=0xC2).contains(&w[1])).expect("a JPEG frame header");
            let pixels = f64::from(u16::from_be_bytes([jpeg[sof + 7], jpeg[sof + 8]]));
            assert!((pixels - width).abs() <= 1.0, "picture {pixels} px wide for a {width} px page");
            let r = go("page.read", json!({ "filter": "Não" })).await?;
            let n = r["elements"][0]["n"].as_u64().unwrap();
            let at = go("page.click", json!({ "element": n })).await?; // brings it into view
            drop(at);
            let r = go("page.read", json!({ "filter": "Sim" })).await?;
            let sim = r["elements"][0]["n"].as_u64().unwrap() as usize;
            let mut pg = super::Page::attach(&ws).await?;
            let (x, y) = pg.locate(sim).await?;
            pg.detach().await;
            go("page.click", json!({ "x": x, "y": y })).await?;
            let r = go("page.read", json!({})).await?;
            let state = |l: &str| r["elements"].as_array().unwrap().iter().find(|e| e["label"] == l).unwrap()["checked"].clone();
            assert_eq!((state("Sim"), state("Não"), state("Revisar")), (json!(true), json!(false), json!(false)));
            assert!(go("page.click", json!({ "x": 5000, "y": 10 })).await.is_err(), "outside the picture");

            // replace, then clearing.
            let name = find("Nome")["n"].clone();
            go("page.type", json!({ "element": name, "text": "Not Again, Ray", "replace": true })).await?;
            let r = go("page.read", json!({ "filter": "Nome" })).await?;
            assert_eq!(r["elements"][0]["value"], "Not Again, Ray");
            go("page.type", json!({ "element": name, "text": " 2" })).await?;
            let r = go("page.read", json!({ "filter": "Nome" })).await?;
            assert!(r["elements"][0]["value"].as_str().unwrap().ends_with(" 2"), "appending stays the default");
            go("page.type", json!({ "element": name, "text": "", "replace": true })).await?;
            let r = go("page.read", json!({ "filter": "Nome" })).await?;
            assert!(r["elements"][0].get("value").is_none(), "cleared: {r}");

            // Keys: Cmd+A selects on macOS, Escape and Tab arrive.
            go("page.type", json!({ "element": name, "text": "abc" })).await?;
            go("page.press", json!({ "key": if cfg!(target_os = "macos") { "Cmd+A" } else { "Ctrl+A" } })).await?;
            let mut pg = super::Page::attach(&ws).await?;
            let sel = pg.eval("(() => { const e = document.getElementById('name'); return [e.selectionStart, e.selectionEnd]; })()").await?;
            pg.detach().await;
            assert_eq!(sel, json!([0, 3]), "select all");
            let r = go("page.press", json!({ "key": "Tab" })).await?;
            assert_eq!(r["focused"], "Senha");
            go("page.press", json!({ "key": "ArrowDown", "times": 3 })).await?;
            let mut pg = super::Page::attach(&ws).await?;
            let keys = pg.eval("document.body.dataset.keys").await?;
            pg.detach().await;
            assert!(keys.as_str().unwrap().ends_with("Tab ArrowDown ArrowDown ArrowDown"), "{keys}");

            // The wheel over the panel scrolls the panel, and says when it stops.
            let r = go("page.read", json!({ "filter": "Acessar" })).await?;
            let deep = r["elements"][0]["n"].clone();
            let mut pg = super::Page::attach(&ws).await?;
            let panel = pg.eval("(() => { const r = document.getElementById('panel').getBoundingClientRect(); return [r.left + r.width / 2, r.top + 10]; })()").await?;
            pg.detach().await;
            let (px, py) = (panel[0].as_f64().unwrap(), panel[1].as_f64().unwrap());
            go("page.scroll", json!({ "x": px, "y": py, "dy": -2000 })).await?;
            let r = go("page.scroll", json!({ "x": px, "y": py, "dy": 300 })).await?;
            assert_eq!(r["moved"], true);
            let r = go("page.scroll", json!({ "x": px, "y": py, "dy": 5000 })).await?;
            assert_eq!(r["moved"], true);
            // The panel does not hand the wheel on to the page at its end
            // (overscroll-behavior above): on a short page, as on the Windows
            // box's small screen, the page would scroll instead, and `moved`
            // would rightly say so (measured 29.11.2026: panel at 501.5 of
            // 502, page moved 198.5).
            let r = go("page.scroll", json!({ "x": px, "y": py, "dy": 5000 })).await?;
            assert_eq!(r["moved"], false, "at the end");
            let _ = deep;

            // A menu that scrolls smoothly, as YouTube Studio's does: the
            // click lands on the item that was named, not on the one that
            // slid under the pointer while the menu was still moving.
            let mut pg = super::Page::attach(&ws).await?;
            pg.eval("(() => { const n = document.getElementById('nav'); n.addEventListener('mousedown', () => { document.body.dataset.pressedAt = n.scrollTop; }, true); })()").await?;
            pg.detach().await;
            let r = go("page.read", json!({ "filter": "Configurações" })).await?;
            go("page.click", json!({ "element": r["elements"][0]["n"] })).await?;
            let mut pg = super::Page::attach(&ws).await?;
            let (opened, pressed_at, rests_at) = (
                pg.eval("document.body.dataset.opened || null").await?,
                pg.eval("Number(document.body.dataset.pressedAt)").await?,
                pg.eval("document.getElementById('nav').scrollTop").await?,
            );
            pg.detach().await;
            // Measured with the animation left on: the press arrived with the
            // menu 1.5px into a 70px move. Here that still hit the right item;
            // on a heavier page it is further along, and it was the next one.
            assert!(rests_at.as_f64().unwrap() > 0.0, "the menu had to scroll");
            assert_eq!(pressed_at, rests_at, "the press arrived while the menu was still moving");
            assert_eq!(opened, "settings");

            // Nameless boxes with their sentence beside them: one inside a
            // component with the words in its host, one with no role at all.
            let r = go("page.read", json!({ "filter": "permanente" })).await?;
            assert_eq!(r["elements_total"], 1, "{r}");
            let confirm = &r["elements"][0];
            assert_eq!((confirm["role"].as_str(), confirm["checked"].as_bool(), confirm["label"].as_str()), (Some("checkbox"), Some(false), Some("")));
            assert_eq!(confirm["near"], "Entendo que a exclusão é permanente");
            go("page.click", json!({ "element": confirm["n"] })).await?;
            let r = go("page.read", json!({ "filter": "comentários" })).await?;
            assert_eq!(r["elements_total"], 1, "{r}");
            assert_eq!(r["elements"][0]["checked"], false);
            let r = go("page.read", json!({ "filter": "permanente" })).await?;
            assert_eq!(r["elements"][0]["checked"], true);
            // An empty answer says what it was asked of which element.
            let r = go("page.read", json!({ "within": 0, "filter": "permanente" })).await?;
            assert_eq!(r["elements_total"], 0);
            let note = r["note"].as_str().unwrap_or_default();
            assert!(note.contains("inside element 0 (input \"Nome\")"), "{r}");

            // The open dialog on its own: the one on top, not the empty shell
            // shown after it.
            let r = go("page.read", json!({ "dialog": true })).await?;
            let labels: Vec<String> = r["elements"].as_array().unwrap().iter().map(|e| format!("{}{}", e["label"].as_str().unwrap(), e["near"].as_str().unwrap_or(""))).collect();
            assert!(labels.iter().any(|l| l.contains("permanente")) && !labels.iter().any(|l| l == "Salvar"), "{labels:?}");
            assert!(go("page.read", json!({ "dialog": true, "within": 1 })).await.is_err());
            let err = go("page.read", json!({ "within": 9999 })).await.unwrap_err();
            assert_eq!(format!("{err:#}"), "there is no element 9999 on the page now; read_page again, the page may have changed");

            // A button that makes its input when pressed, as YouTube Studio's
            // localized thumbnail does: no file_inputs entry to aim at, so the
            // files go through the dialog the click opens, caught before it
            // shows. Without Page.enable this failed: no chooser event came.
            let r = go("page.read", json!({ "filter": "Miniatura" })).await?;
            let thumb = r["elements"][0]["n"].clone();
            assert!(r["file_inputs"].as_array().unwrap().iter().all(|f| f["accept"] != "image/*"), "{r}");
            let picking = std::time::Instant::now();
            let r = go("page.upload", json!({ "path": clip.to_string_lossy(), "element": thumb })).await?;
            assert_eq!(r["title"], "thumb clip.mp4", "{r}");
            assert!(picking.elapsed() >= std::time::Duration::from_secs(1), "the pick took {:?}", picking.elapsed());
            let salvar = go("page.read", json!({ "filter": "Salvar" })).await?["elements"][0]["n"].clone();
            let err = go("page.upload", json!({ "path": clip.to_string_lossy(), "element": salvar })).await.unwrap_err();
            assert!(format!("{err:#}").contains("opened no file dialog"), "{err:#}");
            assert!(go("page.upload", json!({ "path": clip.to_string_lossy(), "element": thumb, "input": 0 })).await.is_err());

            // A file into a hidden input inside a shadow root.
            let r = go("page.upload", json!({ "path": clip.to_string_lossy() })).await?;
            assert_eq!(r["title"], "got clip.mp4:20000000", "{r}");
            assert!(go("page.upload", json!({ "path": "/etc/hosts" })).await.is_err());
            assert!(go("page.upload", json!({ "path": clip.to_string_lossy(), "input": 3 })).await.is_err());
            anyhow::Ok(())
        }
        .await;

        let _ = child.kill();
        let _ = child.wait();
        let _ = std::fs::remove_dir_all(&upload_dir);
        let _ = std::fs::remove_dir_all(&dir);
        result.unwrap();
    }
}
