//! Platform-neutral core: the key state machine, fuzzy search, hint dialogs and the
//! saved app hints. Input arrives as abstract [`Key`]s, from a global hook (Windows) or
//! from the focused webview (Wayland/niri). All OS calls go through `crate::platform`.
use crate::keys::{self, Kind, Win, WinId};
use crate::platform;
use fuzzy_matcher::skim::SkimMatcherV2;
use fuzzy_matcher::FuzzyMatcher;
use serde::Serialize;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};
use tauri::AppHandle;
use tauri::Emitter;

const MAX_HINT: usize = 4;

/// Keyboard input, already translated from the platform's key codes.
#[derive(Clone, Copy, PartialEq, Debug)]
#[cfg_attr(not(windows), allow(dead_code))] // Activate/Search come only from global hooks
pub enum Key {
    /// Open/close the switcher (Right Alt on Windows).
    Activate,
    /// Pressed while Activate is held: open in search mode (Right Shift on Windows).
    Search,
    /// Esc or CapsLock.
    Esc,
    Back,
    Enter,
    Up,
    Down,
    Delete,
    /// Either Ctrl selects the active window; Ctrl+P pins previews, Ctrl+Enter opens.
    Ctrl,
    /// Left Alt: held + j/k = down/up.
    Alt,
    /// Hold Shift to inspect previews without immediately following a hint.
    Preview,
    /// `\`: hint for this window.
    HintWindow,
    /// `|`: saved hint for every window of the app.
    HintApp,
    /// `/`: hint mode -> search mode.
    Slash,
    /// Lowercase letter/digit, or ' ', '-', '.'.
    Char(char),
    /// A shifted number-row symbol, used as a digit only while previewing hints.
    ShiftDigit(char),
    Other,
}

impl Key {
    /// From a DOM `KeyboardEvent.key`, for platforms where the overlay has real focus.
    pub fn from_dom(key: &str) -> Key {
        match key {
            "Escape" | "CapsLock" => Key::Esc,
            "Backspace" => Key::Back,
            "Enter" => Key::Enter,
            "ArrowUp" => Key::Up,
            "ArrowDown" => Key::Down,
            "Delete" => Key::Delete,
            "Alt" => Key::Alt,
            "Control" => Key::Ctrl,
            "Shift" => Key::Preview,
            "\\" => Key::HintWindow,
            "|" => Key::HintApp,
            "/" => Key::Slash,
            _ => {
                let mut cs = key.chars();
                match (cs.next(), cs.next()) {
                    (Some(c), None) if ")!@#$%^&*(".contains(c) => {
                        Key::ShiftDigit((b'0' + ")!@#$%^&*(".find(c).unwrap() as u8) as char)
                    }
                    (Some(c), None) if c.is_ascii_alphanumeric() || " -.".contains(c) => {
                        Key::Char(c.to_ascii_lowercase())
                    }
                    _ => Key::Other,
                }
            }
        }
    }

    fn hint_scope(self) -> Option<Scope> {
        match self {
            Key::HintWindow => Some(Scope::Window),
            Key::HintApp => Some(Scope::App),
            _ => None,
        }
    }
}

struct Search {
    query: String,
    sel: usize,
    /// (index into State::wins, matched char indices in `haystack`), best first.
    hits: Vec<(usize, Vec<usize>)>,
}

#[derive(Clone, Copy, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Scope {
    Window,
    App,
}

/// The hint dialog, for one window (`\`) or every window of its app (`|`).
#[derive(Clone, Serialize)]
pub(crate) struct Edit {
    pub(crate) scope: Scope,
    pub(crate) id: WinId,
    pub(crate) app: String,
    pub(crate) title: String,
    pub(crate) current: String,
    pub(crate) kind: Kind,
    pub(crate) keys: String,
    pub(crate) error: Option<String>,
}

struct State {
    open: bool,
    activate_held: bool,
    /// Enter was pressed with Activate held (Alt-Tab style): releasing Activate switches.
    cycling: bool,
    alt_held: bool,
    alt_swallowed: bool,
    preview_held: bool,
    /// Right Shift is down (so key repeat doesn't keep toggling search).
    search_held: bool,
    ctrl_held: bool,
    /// Ctrl+P: previews stay on without holding Shift, in every mode, until toggled off.
    previews_pinned: bool,
    typed: String,
    selected: Option<WinId>,
    /// The window active before the overlay opened (first in the recency list).
    active: Option<WinId>,
    wins: Vec<Win>,
    search: Option<Search>,
    edit: Option<Edit>,
    /// Del was pressed once on this window; a second Del closes it, any other key cancels.
    closing: Option<WinId>,
    /// User-chosen hints per window; restored across Keytab restarts on Niri.
    custom: BTreeMap<WinId, String>,
    /// User-chosen hints per app (lowercase app name). Saved to disk.
    app_hints: BTreeMap<String, String>,
}

static STATE: Mutex<State> = Mutex::new(State {
    open: false,
    activate_held: false,
    cycling: false,
    alt_held: false,
    alt_swallowed: false,
    preview_held: false,
    search_held: false,
    ctrl_held: false,
    previews_pinned: false,
    typed: String::new(),
    selected: None,
    active: None,
    wins: Vec::new(),
    search: None,
    edit: None,
    closing: None,
    custom: BTreeMap::new(),
    app_hints: BTreeMap::new(),
});
static APP: OnceLock<AppHandle> = OnceLock::new();
static OVERLAY: OnceLock<platform::Overlay> = OnceLock::new();

pub fn init(app: AppHandle, overlay: platform::Overlay) {
    let mut state = STATE.lock().unwrap();
    state.app_hints = load_app_hints();
    state.previews_pinned = crate::settings::get().previews_on;
    #[cfg(target_os = "linux")]
    if let Some(session) = platform::window_hint_session() {
        state.custom = crate::window_hints::load(&hints_path().with_file_name("window-hints.json"), session).unwrap_or_else(|e| {
            eprintln!("keytab: couldn't restore window hints: {e}");
            BTreeMap::new()
        });
    } else {
        eprintln!("keytab: couldn't identify the Niri instance; window hints remain in memory only");
    }
    let _ = APP.set(app);
    let _ = OVERLAY.set(overlay);
}

// ---- saved app hints -------------------------------------------------------------

fn hints_path() -> PathBuf {
    crate::settings::config_dir().join("app-hints.json")
}

/// One app on the settings window's Hints page.
#[derive(Serialize, Debug, PartialEq)]
pub struct HintApp {
    /// Lowercase app name: the key in app-hints.json.
    pub app: String,
    /// As shown in the switcher ("Vivaldi"); the key itself when the app isn't running.
    pub name: String,
    /// The saved hint, or the automatic one the app's most recent window has right now.
    pub hint: String,
    pub saved: bool,
    /// Open windows of the app.
    pub windows: usize,
    /// One of its windows, for the app icon (`http://icon.localhost/<id>`).
    pub icon: Option<WinId>,
}

/// Saved app hints, then every other open app with its current automatic hint. `open` is the
/// current window list (platform::list), most recent first.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn hint_apps(mut open: Vec<Win>) -> Vec<HintApp> {
    let s = STATE.lock().unwrap();
    keys::assign(&mut open, &s.custom, &s.app_hints);
    let mut out: Vec<HintApp> = s.app_hints.iter().map(|(app, hint)| {
        let wins: Vec<&Win> = open.iter().filter(|w| w.app.to_lowercase() == *app).collect();
        HintApp { app: app.clone(), name: wins.first().map_or(app.clone(), |w| w.app.clone()), hint: hint.clone(), saved: true, windows: wins.len(), icon: wins.first().map(|w| w.id) }
    }).collect();
    for w in &open {
        let app = w.app.to_lowercase();
        if out.iter().any(|h| h.app == app) { continue; }
        let windows = open.iter().filter(|x| x.app.to_lowercase() == app).count();
        out.push(HintApp { app, name: w.app.clone(), hint: w.key.clone(), saved: false, windows, icon: Some(w.id) });
    }
    out
}

/// Why `hint` can't be saved for `app`, if it can't: not 1-4 letters/digits, or not
/// prefix-free against the other hints you set (the same rule as the hint dialog).
pub fn check_app_hint(app: &str, hint: &str) -> Option<String> {
    let hint = hint.to_lowercase();
    if hint.is_empty() || hint.len() > MAX_HINT || !hint.bytes().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit()) {
        return Some(format!("Use 1 to {MAX_HINT} letters or digits"));
    }
    if app.trim().is_empty() {
        return Some("Choose an app".into());
    }
    let s = STATE.lock().unwrap();
    let e = Edit { scope: Scope::App, id: 0, app: app.trim().into(), title: String::new(), current: String::new(), kind: Kind::Auto, keys: hint, error: None };
    clash(&s.wins, &s.custom, &s.app_hints, &e)
}

/// Save (or change) an app hint from the settings window.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn set_app_hint(app: &str, hint: &str) -> Result<(), String> {
    if let Some(e) = check_app_hint(app, hint) { return Err(e); }
    let mut guard = STATE.lock().unwrap();
    let s = &mut *guard;
    s.app_hints.insert(app.trim().to_lowercase(), hint.to_lowercase());
    save_app_hints(&s.app_hints);
    if s.open {
        keys::assign(&mut s.wins, &s.custom, &s.app_hints);
        emit(s);
    }
    Ok(())
}

/// Forget saved app hints (settings window): one app, or all of them with `None`.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn remove_app_hint(app: Option<&str>) {
    let mut guard = STATE.lock().unwrap();
    let s = &mut *guard;
    let before = s.app_hints.len();
    match app {
        Some(app) => { s.app_hints.remove(app); }
        None => s.app_hints.clear(),
    }
    if s.app_hints.len() != before {
        save_app_hints(&s.app_hints);
        if s.open {
            keys::assign(&mut s.wins, &s.custom, &s.app_hints);
            emit(s);
        }
    }
}

fn load_app_hints() -> BTreeMap<String, String> {
    let Ok(text) = std::fs::read_to_string(hints_path()) else { return BTreeMap::new() };
    serde_json::from_str(&text).unwrap_or_else(|e| {
        // Keep the unreadable file instead of overwriting it on the next save.
        let _ = std::fs::rename(hints_path(), hints_path().with_extension("json.bad"));
        eprintln!("keytab: ignoring corrupt {}: {e}", hints_path().display());
        BTreeMap::new()
    })
}

fn save_app_hints(hints: &BTreeMap<String, String>) {
    let path = hints_path();
    let _ = std::fs::create_dir_all(path.parent().unwrap());
    if let Err(e) = std::fs::write(&path, serde_json::to_string_pretty(hints).unwrap()) {
        eprintln!("keytab: couldn't save {}: {e}", path.display());
    }
}

#[cfg(target_os = "linux")]
fn persist_window_hints(hints: &BTreeMap<WinId, String>) {
    if APP.get().is_none() { return; }
    if let Some(session) = platform::window_hint_session() {
        if let Err(e) = crate::window_hints::save(&hints_path().with_file_name("window-hints.json"), session, hints) {
            eprintln!("keytab: couldn't save window hints: {e}");
        }
    }
}

// ---- view ------------------------------------------------------------------------

#[derive(Clone, Serialize)]
pub(crate) struct Row<'a> {
    #[serde(flatten)]
    pub(crate) win: &'a Win,
    pub(crate) hits: &'a [usize],
}

#[derive(Clone, Serialize)]
pub(crate) struct SearchView<'a> {
    pub(crate) query: &'a str,
    pub(crate) sel: usize,
}

#[derive(Clone, Serialize)]
pub(crate) struct View<'a> {
    pub(crate) rows: Vec<Row<'a>>,
    pub(crate) typed: &'a str,
    pub(crate) search: Option<SearchView<'a>>,
    pub(crate) edit: Option<&'a Edit>,
    /// True when the overlay has keyboard focus and the webview must forward keys.
    pub(crate) dom_input: bool,
    /// Shift is held (hints wait for its release).
    pub(crate) preview: bool,
    /// Ctrl+P has previews on regardless of Shift.
    pub(crate) pinned: bool,
    pub(crate) selected: Option<WinId>,
    /// Del is armed on this window: the next Del closes it.
    pub(crate) closing: Option<WinId>,
}

fn emit(s: &State) {
    let Some(_app) = APP.get() else { return };
    let (rows, search) = match &s.search {
        Some(q) => (
            q.hits.iter().map(|(i, h)| Row { win: &s.wins[*i], hits: h }).collect(),
            Some(SearchView { query: &q.query, sel: q.sel }),
        ),
        None => (ordered_hints(s).into_iter().filter(|w| !s.preview_held || w.key.starts_with(&s.typed)).map(|w| Row { win: w, hits: &[] }).collect(), None),
    };
    let selected = selection(s);
    let view = View { rows, typed: &s.typed, search, edit: s.edit.as_ref(), dom_input: !platform::GLOBAL_INPUT, preview: s.preview_held, pinned: s.previews_pinned, selected, closing: s.closing };
    #[cfg(windows)]
    let _ = _app.emit_to("main", "view", view);
    #[cfg(target_os = "linux")]
    platform::render(&view);
}

/// Replay state once the webview has installed its listener (including cold starts).
pub fn refresh() {
    emit(&STATE.lock().unwrap());
}

/// The native search field owns text editing, selection, and the caret.
#[cfg(target_os = "linux")]
pub fn set_query(query: String) {
    let mut s = STATE.lock().unwrap();
    let hits = rank(&s.wins, &query);
    let lead = leads(&s.wins, s.active);
    let Some(search) = s.search.as_mut() else { return };
    search.query = query;
    search.hits = hits;
    search.sel = first_sel(&search.query, search.hits.len(), lead);
    s.closing = None;
    if s.ctrl_held { select_active(&mut s); }
    emit(&s);
}

// ---- search ----------------------------------------------------------------------

/// What search matches against. The UI splits it back into app / title for highlighting.
/// A title that only repeats the app name (any case) isn't shown, so it mustn't match either.
fn haystack(w: &Win) -> String {
    if w.title.to_lowercase() == w.app.to_lowercase() { w.app.clone() } else { format!("{} {}", w.app, w.title) }
}

/// fzf-style: space-separated terms must all fuzzy-match; scores add up.
/// Ties keep MRU order (stable sort). Empty query lists everything.
fn rank(wins: &[Win], query: &str) -> Vec<(usize, Vec<usize>)> {
    let m = SkimMatcherV2::default();
    let mut hits: Vec<(i64, usize, Vec<usize>)> = wins
        .iter()
        .enumerate()
        .filter_map(|(i, w)| {
            let hay = haystack(w);
            let (mut score, mut idx) = (0, Vec::new());
            for term in query.split_whitespace() {
                let (s, ix) = m.fuzzy_indices(&hay, term)?;
                score += s;
                idx.extend(ix);
            }
            Some((score, i, idx))
        })
        .collect();
    hits.sort_by_key(|h| std::cmp::Reverse(h.0));
    hits.into_iter().map(|(_, i, ix)| (i, ix)).collect()
}

// ---- open / close / switch -------------------------------------------------------

fn open(s: &mut State) {
    #[cfg(windows)]
    let wins = {
        s.custom.retain(|&id, _| platform::alive(id));
        platform::list()
    };
    #[cfg(target_os = "linux")]
    let wins = {
        let Some(wins) = platform::list() else { return };
        let previous = s.custom.len();
        s.custom.retain(|id, _| wins.iter().any(|w| w.id == *id));
        if s.custom.len() != previous { persist_window_hints(&s.custom); }
        wins
    };
    // Before hiding: a hidden active window is still the one to switch away from.
    s.active = wins.first().map(|w| w.id);
    s.wins = without_hidden(wins);
    keys::assign(&mut s.wins, &s.custom, &s.app_hints);
    s.typed.clear();
    s.selected = None;
    s.search = None;
    s.edit = None;
    s.open = true;
    if s.ctrl_held { select_active(s); }
    emit(s);
    if let Some(w) = OVERLAY.get() {
        platform::show(w);
    }
}

/// An empty query lists every window in recency order, so start on the previous one like
/// hint mode does (selected_hint); a real query starts on its best match. `lead`: the first
/// row is the active window (it isn't when that window is hidden).
fn first_sel(query: &str, hits: usize, lead: bool) -> usize {
    usize::from(lead && query.is_empty() && hits > 1)
}

fn leads(wins: &[Win], active: Option<WinId>) -> bool {
    active.is_none_or(|a| wins.first().is_some_and(|w| w.id == a))
}

fn open_search(s: &mut State) {
    if !s.open {
        open(s);
        if !s.open { return; }
    }
    let hits = rank(&s.wins, "");
    s.search = Some(Search { query: String::new(), sel: first_sel("", hits.len(), leads(&s.wins, s.active)), hits });
    if s.ctrl_held { select_active(s); }
    emit(s);
}

fn close(s: &mut State) {
    s.open = false;
    s.cycling = false;
    s.preview_held = false;
    if !platform::GLOBAL_INPUT {
        s.alt_held = false;
        s.alt_swallowed = false;
        s.ctrl_held = false;
        s.search_held = false;
    }
    s.typed.clear();
    s.selected = None;
    s.active = None;
    s.search = None;
    s.edit = None;
    s.closing = None;
    s.wins.clear();
    if let Some(w) = OVERLAY.get() {
        platform::hide(w);
    }
    emit(s);
}

fn switch_to(s: &mut State, id: WinId) {
    close(s);
    // Off the input thread: a Windows hook callback must return fast.
    std::thread::spawn(move || platform::focus(id));
}

/// Entry points for the UI and command line.
pub fn toggle() {
    let mut s = STATE.lock().unwrap();
    if s.open { close(&mut s) } else { open(&mut s) }
}
pub fn search() {
    open_search(&mut STATE.lock().unwrap());
}
pub fn hide() {
    let mut s = STATE.lock().unwrap();
    if s.open { close(&mut s) }
}
pub fn activate(id: WinId) {
    switch_to(&mut STATE.lock().unwrap(), id);
}

/// Is the switcher showing (the auto-updater waits until it isn't).
#[cfg_attr(not(windows), allow(dead_code))]
pub fn is_open() -> bool {
    STATE.lock().unwrap().open
}

/// The "previews on by default" setting changed: apply it now, like Ctrl+P.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn set_previews_pinned(on: bool) {
    let mut s = STATE.lock().unwrap();
    s.previews_pinned = on;
    if s.open { emit(&s); }
}

// ---- mouse -----------------------------------------------------------------------

/// Select a visible row by window id, in either mode. True if the selection changed.
fn select_row(s: &mut State, id: WinId) -> bool {
    let before = (s.selected, s.search.as_ref().map(|q| q.sel));
    if let Some(i) = s.search.as_ref().and_then(|q| q.hits.iter().position(|(i, _)| s.wins[*i].id == id)) {
        s.search.as_mut().unwrap().sel = i;
    } else if s.search.is_none() && s.wins.iter().any(|w| w.id == id && w.key.starts_with(&s.typed)) {
        s.selected = Some(id);
    }
    before != (s.selected, s.search.as_ref().map(|q| q.sel))
}

/// A row's close button or a middle click. With confirmation on, the first click arms the
/// row (it turns red, like Del) and a second click closes it.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn close_window(id: WinId) {
    let mut s = STATE.lock().unwrap();
    if !s.open || s.edit.is_some() || !s.wins.iter().any(|w| w.id == id) { return; }
    if crate::settings::get().confirm_close && s.closing != Some(id) {
        // Selected too, so the footer's Del confirms this same window.
        select_row(&mut s, id);
        s.closing = Some(id);
        emit(&s);
        return;
    }
    s.closing = None;
    remove_window(&mut s, id);
}

/// Close a window and drop it from the list, keeping the mode (hints or search).
fn remove_window(s: &mut State, id: WinId) {
    platform::close(id);
    drop_rows(s, |w| w.id == id);
}

/// Take windows off the list (closed or hidden), keeping the mode (hints or search).
fn drop_rows(s: &mut State, gone: impl Fn(&Win) -> bool) {
    s.wins.retain(|w| !gone(w));
    s.typed.clear();
    s.selected = None;
    if s.wins.is_empty() { return close(s); }
    let lead = leads(&s.wins, s.active);
    if let Some(q) = s.search.as_mut() {
        q.hits = rank(&s.wins, &q.query);
        q.sel = first_sel(&q.query, q.hits.len(), lead).min(q.hits.len().saturating_sub(1));
    }
    emit(s);
}

// ---- hidden windows --------------------------------------------------------------

/// Windows the user hid (settings `hidden`) never reach the switcher.
pub fn without_hidden(mut wins: Vec<Win>) -> Vec<Win> {
    let hidden = crate::settings::get().hidden;
    if !hidden.is_empty() {
        wins.retain(|w| !hidden.iter().any(|h| h.matches(&w.app, &w.title)));
    }
    wins
}

/// A row's hide button (Shift+click: `app`): keep this window, or every window of its app,
/// out of the switcher from now on. Settings > Switcher lists them to bring them back.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn hide_window(id: WinId, app: bool) {
    let mut s = STATE.lock().unwrap();
    if !s.open || s.edit.is_some() { return; }
    hide_in(&mut s, id, app);
}

fn hide_in(s: &mut State, id: WinId, app: bool) {
    let Some(w) = s.wins.iter().find(|w| w.id == id) else { return };
    let rule = crate::settings::Hidden { app: w.app.clone(), title: (!app).then(|| w.title.clone()) };
    let mut settings = crate::settings::get();
    if !settings.hidden.contains(&rule) {
        settings.hidden.push(rule.clone());
        crate::settings::set(settings.clone());
        // The settings window, if open, lists the new entry.
        if let Some(app) = APP.get() { let _ = app.emit("settings", settings); }
    }
    s.closing = None;
    drop_rows(s, |w| rule.matches(&w.app, &w.title));
}

/// A row's hint button: the hint dialog for that window (or, `app`, for its app).
#[cfg_attr(not(windows), allow(dead_code))]
pub fn edit_hint(id: WinId, app: bool) {
    let mut s = STATE.lock().unwrap();
    if !s.open { return; }
    let Some(i) = s.wins.iter().position(|w| w.id == id) else { return };
    s.closing = None;
    start_edit(&mut s, i, if app { Scope::App } else { Scope::Window });
    emit(&s);
}

/// A click on a footer key: does what pressing that key does.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn press(name: &str) {
    let key = match name {
        "Enter" => Key::Enter,
        "Esc" => Key::Esc,
        "Back" => Key::Back,
        "Delete" => Key::Delete,
        "HintWindow" => Key::HintWindow,
        "HintApp" => Key::HintApp,
        "Up" => Key::Up,
        "Down" => Key::Down,
        "hide" => {
            let mut s = STATE.lock().unwrap();
            if !s.open || s.edit.is_some() { return; }
            if let Some(id) = selection(&s) { hide_in(&mut s, id, false); }
            return;
        }
        "pin" | "search" | "current" => {
            let mut s = STATE.lock().unwrap();
            if !s.open || s.edit.is_some() { return; }
            s.closing = None;
            match name {
                "pin" => s.previews_pinned = !s.previews_pinned,
                "current" => select_active(&mut s),
                _ if s.search.is_some() => {
                    s.search = None;
                    s.typed.clear();
                    s.selected = None;
                }
                _ => return open_search(&mut s),
            }
            return emit(&s);
        }
        _ => return,
    };
    on_key(key, true);
    on_key(key, false);
}

// ---- keys ------------------------------------------------------------------------

/// Feed one key event. Returns true if keytab used it (a global hook should swallow it).
pub fn on_key(key: Key, down: bool) -> bool {
    let mut s = STATE.lock().unwrap();
    match key {
        Key::Preview => {
            if !s.open { return false; }
            let was_held = std::mem::replace(&mut s.preview_held, down);
            if was_held && !down && s.search.is_none() && s.edit.is_none() {
                if let Some(id) = unique_hint(&s.wins, &s.typed) {
                    switch_to(&mut s, id);
                    return true;
                }
            }
            if was_held != down { emit(&s); }
            return true;
        }
        Key::Activate => {
            if down && !s.activate_held {
                if s.open { close(&mut s) } else { open(&mut s) }
            } else if !down && s.cycling {
                s.cycling = false;
                if let Some(id) = selection(&s) { switch_to(&mut s, id); }
            }
            s.activate_held = down;
            return true;
        }
        // With Activate held, Right Shift opens straight into search. On its own, while
        // open, it flips between hint mode and search mode.
        Key::Search => {
            let was_held = std::mem::replace(&mut s.search_held, down);
            let pressed = down && !was_held;
            if !pressed || s.cycling {
                return s.open;
            }
            if s.activate_held || (s.open && s.search.is_none() && s.edit.is_none()) {
                open_search(&mut s);
            } else if s.open && s.edit.is_none() {
                s.search = None;
                s.typed.clear();
                s.selected = None;
                emit(&s);
            }
            return s.open;
        }
        // Alt is swallowed while open, else the app behind sees a bare Alt tap (the J/K
        // never reach it) and opens its menu bar. Swallow the release only if we swallowed
        // the press, so an Alt held from before opening isn't left stuck down.
        Key::Alt => {
            if !down {
                s.alt_held = false;
                return std::mem::take(&mut s.alt_swallowed);
            }
            if !s.alt_held {
                s.alt_held = true;
                s.alt_swallowed = s.open;
            }
            return s.alt_swallowed;
        }
        Key::Ctrl => {
            let pressed = down && !s.ctrl_held;
            s.ctrl_held = down;
            if pressed && s.open && s.edit.is_none() {
                select_active(&mut s);
                s.closing = None;
                emit(&s);
            }
            return false;
        }
        _ => {}
    }
    // Activate+Enter works like Alt-Tab: the first Enter keeps the previous window selected
    // (Shift: the oldest), each further Enter steps back in history (Shift: forward), and
    // releasing Activate switches.
    if key == Key::Enter && down && s.activate_held && s.edit.is_none() {
        if !s.open {
            open(&mut s);
            if !s.open { return true; }
        }
        let back = !(s.preview_held || s.search_held);
        cycle(&mut s, back);
        return true;
    }
    if !s.open || !down {
        return false;
    }
    if s.ctrl_held {
        if key == Key::Char('p') && s.edit.is_none() {
            s.previews_pinned = !s.previews_pinned;
            emit(&s);
            return true;
        }
        if !matches!(key, Key::Enter | Key::HintWindow | Key::HintApp) { return false; }
    }
    // Any key but a second Del disarms a pending close; Esc then only cancels it.
    let armed = s.closing.take();
    if armed.is_some() {
        emit(&s);
        if key == Key::Esc { return true; }
    }
    // Alt+H: hide the selected window from the switcher (Settings > Switcher undoes it).
    // Not Ctrl: pressing Ctrl moves the selection to the current window.
    if key == Key::Char('h') && s.alt_held && s.edit.is_none() {
        if let Some(id) = selection(&s) { hide_in(&mut s, id, false); }
        return true;
    }
    let key = match key {
        Key::ShiftDigit(c) if s.preview_held && s.search.is_none() => Key::Char(c),
        Key::ShiftDigit(_) => Key::Other,
        Key::Char('j') if s.alt_held => Key::Down,
        Key::Char('k') if s.alt_held => Key::Up,
        k => k,
    };
    if s.edit.is_some() {
        return on_edit_key(&mut s, key);
    }
    if s.search.is_some() {
        return on_search_key(&mut s, key, armed);
    }
    match key {
        Key::Esc => close(&mut s),
        Key::Up | Key::Down => {
            let matches: Vec<_> = ordered_hints(&s).into_iter().filter(|w| w.key.starts_with(&s.typed)).map(|w| w.id).collect();
            let current = selected_hint(&s).and_then(|id| matches.iter().position(|m| *m == id)).unwrap_or(0);
            let next = if key == Key::Up { current.saturating_sub(1) } else { (current + 1).min(matches.len().saturating_sub(1)) };
            s.selected = matches.get(next).copied();
            emit(&s);
        }
        // Space works like Enter here; in search it types a space.
        Key::Enter | Key::Char(' ') => {
            if let Some(id) = selected_hint(&s) { switch_to(&mut s, id); }
        }
        Key::Back => {
            s.typed.pop();
            s.selected = None;
            emit(&s);
        }
        Key::Delete => {
            if let Some(id) = selected_hint(&s) {
                if armed != Some(id) && crate::settings::get().confirm_close {
                    s.closing = Some(id);
                    emit(&s);
                    return true;
                }
                remove_window(&mut s, id);
            }
        }
        Key::Char(c) if c.is_ascii_alphanumeric() => {
            let typed = format!("{}{c}", s.typed);
            let hits: Vec<_> = s.wins.iter().filter(|w| w.key.starts_with(&typed)).collect();
            match hits.as_slice() {
                [] => {} // no window has this key: ignore the press
                [w] if w.key == typed && !s.preview_held => {
                    let id = w.id;
                    switch_to(&mut s, id);
                }
                _ => {
                    s.typed = typed;
                    s.selected = None;
                    emit(&s);
                }
            }
        }
        // Edit the selected window among those still matching the hint prefix.
        Key::Slash => open_search(&mut s),
        k if k.hint_scope().is_some() => {
            if let Some(i) = selected_hint(&s).and_then(|id| s.wins.iter().position(|w| w.id == id)) {
                start_edit(&mut s, i, k.hint_scope().unwrap());
                emit(&s);
            }
        }
        _ => return false, // let other keys through untouched
    }
    true
}

fn ordered_hints(s: &State) -> Vec<&Win> {
    let mut wins: Vec<_> = s.wins.iter().collect();
    if !s.typed.is_empty() {
        // A partial hint usually means switching away from the active window.
        wins.sort_by_key(|w| Some(w.id) == s.active);
    }
    wins
}

/// The selected window in either mode.
/// One Activate+Enter press: see on_key.
fn cycle(s: &mut State, back: bool) {
    s.closing = None;
    let rows: Vec<WinId> = match &s.search {
        Some(q) => q.hits.iter().map(|(i, _)| s.wins[*i].id).collect(),
        None => ordered_hints(s).into_iter().filter(|w| w.key.starts_with(&s.typed)).map(|w| w.id).collect(),
    };
    let first = !std::mem::replace(&mut s.cycling, true);
    if rows.is_empty() || (first && back) {
        emit(s);
        return;
    }
    let at = selection(s).and_then(|id| rows.iter().position(|r| *r == id)).unwrap_or(0);
    let next = if first { rows.len() - 1 } else if back { (at + 1) % rows.len() } else { (at + rows.len() - 1) % rows.len() };
    select_row(s, rows[next]);
    emit(s);
}

fn selection(s: &State) -> Option<WinId> {
    s.search.as_ref().map_or_else(|| selected_hint(s), |q| q.hits.get(q.sel).map(|(i, _)| s.wins[*i].id))
}

fn selected_hint(s: &State) -> Option<WinId> {
    let matches: Vec<WinId> = ordered_hints(s).into_iter().filter(|w| w.key.starts_with(&s.typed)).map(|w| w.id).collect();
    if let Some(id) = s.selected.filter(|id| matches.contains(id)) {
        return Some(id);
    }
    // Nothing typed: the previous window, like Alt-Tab (the first row is the current one,
    // unless it's hidden).
    matches.get(usize::from(s.typed.is_empty() && leads(&s.wins, s.active))).or(matches.first()).copied()
}

fn select_active(s: &mut State) {
    let Some(active) = s.active else { return };
    if let Some(q) = s.search.as_mut() {
        if let Some(i) = q.hits.iter().position(|(i, _)| s.wins[*i].id == active) { q.sel = i; }
    } else if s.wins.iter().any(|w| w.id == active && w.key.starts_with(&s.typed)) {
        s.selected = Some(active);
    }
}

fn unique_hint(wins: &[Win], typed: &str) -> Option<WinId> {
    let mut hits = wins.iter().filter(|w| w.key.starts_with(typed));
    let id = hits.next()?.id;
    hits.next().is_none().then_some(id)
}

fn start_edit(s: &mut State, i: usize, scope: Scope) {
    let w = &s.wins[i];
    s.edit = Some(Edit {
        scope,
        id: w.id,
        app: w.app.clone(),
        title: w.title.clone(),
        current: w.key.clone(),
        kind: w.kind,
        keys: String::new(),
        error: None,
    });
}

fn on_search_key(s: &mut State, key: Key, armed: Option<WinId>) -> bool {
    let q = s.search.as_mut().unwrap();
    match key {
        Key::Esc => {
            close(s);
            return true;
        }
        Key::Enter => {
            if let Some(id) = q.hits.get(q.sel).map(|(i, _)| s.wins[*i].id) {
                switch_to(s, id);
            }
            return true;
        }
        Key::Delete => {
            let Some(&(i, _)) = q.hits.get(q.sel) else { return true };
            if armed != Some(s.wins[i].id) && crate::settings::get().confirm_close {
                s.closing = Some(s.wins[i].id);
                emit(s);
                return true;
            }
            platform::close(s.wins[i].id);
            s.wins.remove(i);
            q.query.clear();
            q.hits = rank(&s.wins, "");
            q.sel = first_sel("", q.hits.len(), leads(&s.wins, s.active));
        }
        k if k.hint_scope().is_some() => {
            if let Some(&(i, _)) = q.hits.get(q.sel) {
                start_edit(s, i, k.hint_scope().unwrap());
            }
        }
        Key::Up => q.sel = q.sel.saturating_sub(1),
        Key::Down => q.sel = (q.sel + 1).min(q.hits.len().saturating_sub(1)),
        Key::Back => {
            q.query.pop();
            q.hits = rank(&s.wins, &q.query);
            q.sel = first_sel(&q.query, q.hits.len(), leads(&s.wins, s.active));
        }
        Key::Char(c) => {
            q.query.push(c);
            q.hits = rank(&s.wins, &q.query);
            q.sel = 0;
        }
        Key::Slash => return true,
        _ => return false,
    }
    emit(s);
    true
}

/// Hint dialog: type 1-4 letters/digits, Enter saves, Delete resets to the automatic
/// hint, Esc goes back. Saving drops to letter mode so the new hint is visible.
fn on_edit_key(s: &mut State, key: Key) -> bool {
    let e = s.edit.as_mut().unwrap();
    let app = e.app.to_lowercase();
    match key {
        Key::Esc => s.edit = None,
        Key::Up | Key::Down => {}
        Key::Delete => {
            match e.scope {
                Scope::Window => {
                    s.custom.remove(&e.id);
                    #[cfg(target_os = "linux")]
                    persist_window_hints(&s.custom);
                }
                Scope::App => {
                    s.app_hints.remove(&app);
                    save_app_hints(&s.app_hints);
                }
            }
            finish_edit(s);
        }
        Key::Enter if e.keys.is_empty() => s.edit = None,
        Key::Enter => {
            e.error = clash(&s.wins, &s.custom, &s.app_hints, e);
            match (e.error.is_some(), e.scope) {
                (true, _) => {}
                (false, Scope::Window) => {
                    s.custom.insert(e.id, e.keys.clone());
                    #[cfg(target_os = "linux")]
                    persist_window_hints(&s.custom);
                    finish_edit(s);
                }
                (false, Scope::App) => {
                    s.app_hints.insert(app, e.keys.clone());
                    save_app_hints(&s.app_hints);
                    finish_edit(s);
                }
            }
        }
        // Report a clash while typing, before Enter is pressed.
        Key::Back => {
            e.keys.pop();
            e.error = clash(&s.wins, &s.custom, &s.app_hints, e);
        }
        Key::Char(c) if c.is_ascii_alphanumeric() => {
            if e.keys.len() < MAX_HINT {
                e.keys.push(c);
            }
            e.error = clash(&s.wins, &s.custom, &s.app_hints, e);
        }
        _ => return false,
    }
    emit(s);
    true
}

/// A same-app window can extend the app hint with a letter, outside its numbered hints.
fn extends_app_hint(window: &str, app: &str) -> bool {
    window.strip_prefix(app).and_then(|suffix| suffix.as_bytes().first()).is_some_and(u8::is_ascii_lowercase)
}

/// Assigned hints must stay prefix-free (auto keys re-flow around custom hints).
fn clash(wins: &[Win], custom: &BTreeMap<WinId, String>, app_hints: &BTreeMap<String, String>, e: &Edit) -> Option<String> {
    if e.keys.is_empty() { return None; }
    let app = e.app.to_lowercase();
    let name = |id: &WinId| wins.iter().find(|w| w.id == *id).map_or("another window".into(), |w| w.app.clone());
    let windows = custom.iter().filter(|(id, k)| match e.scope {
        Scope::Window => **id != e.id,
        Scope::App => !extends_app_hint(k, &e.keys)
            || !wins.iter().any(|w| w.id == **id && w.app.eq_ignore_ascii_case(&app)),
    });
    let apps = app_hints.iter().filter(|(a, k)| {
        **a != app || (e.scope == Scope::Window && !extends_app_hint(&e.keys, k))
    });
    windows
        .map(|(id, k)| (name(id), k))
        .chain(apps.map(|(a, k)| {
            let shown = wins.iter().find(|w| w.app.to_lowercase() == *a).map_or(a.as_str(), |w| w.app.as_str());
            (format!("every {shown} window"), k)
        }))
        .find(|(_, k)| k.starts_with(e.keys.as_str()) || e.keys.starts_with(k.as_str()))
        .map(|(who, k)| format!("Conflicts with {who} ({})", k.to_uppercase()))
}

fn finish_edit(s: &mut State) {
    s.edit = None;
    s.search = None;
    s.typed.clear();
    keys::assign(&mut s.wins, &s.custom, &s.app_hints);
}

#[cfg(test)]
mod tests {
    use super::{rank, Key};
    use crate::keys::Win;
    static STATE_TEST: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn window_hint_can_extend_its_own_app_hint() {
        let wins = [Win::new(1, "Floorp".into(), String::new())];
        let apps = [("floorp".into(), "b".into())].into();
        let custom = Default::default();
        let mut edit = super::Edit {
            scope: super::Scope::Window, id: 1, app: "Floorp".into(), title: String::new(),
            current: String::new(), kind: super::Kind::App, keys: "bs".into(), error: None,
        };
        assert!(super::clash(&wins, &custom, &apps, &edit).is_none());
        for keys in ["b", "b1"] {
            edit.keys = keys.into();
            assert!(super::clash(&wins, &custom, &apps, &edit).is_some());
        }
        edit.keys = "bs".into();
        edit.app = "Other".into();
        assert!(super::clash(&wins, &custom, &apps, &edit).is_some());
    }

    #[test]
    fn fuzzy() {
        let w = |app: &str, title: &str| Win::new(0, app.into(), title.into());
        let ws = [
            w("Vivaldi", "Adam Basis - YouTube - Vivaldi"),
            w("Discord", "@splep - Discord"),
            w("Spotify", "Spotify Premium"),
            w("Steamwebhelper", "Steam"),
            w("VoiceMeeter Banana", "Voicemeeter Banana"),
        ];
        let top = |q: &str| rank(&ws, q).first().map(|h| ws[h.0].app.as_str());
        assert_eq!(rank(&ws, "").len(), 5); // empty query = everything, MRU order
        assert_eq!(top("spt"), Some("Spotify"));
        assert_eq!(top("ytube"), Some("Vivaldi")); // matches the title too
        assert_eq!(top("disc splep"), Some("Discord")); // multi-term
        assert!(rank(&ws, "zzz").is_empty());
        assert_eq!(rank(&ws, "viv").len(), 1); // a hidden same-as-app title can't supply the 2nd v
    }

    #[test]
    fn dom_keys() {
        assert_eq!(Key::from_dom("A"), Key::Char('a'));
        assert_eq!(Key::from_dom("CapsLock"), Key::Esc);
        assert_eq!(Key::from_dom("|"), Key::HintApp);
        assert_eq!(Key::from_dom("/"), Key::Slash);
        assert_eq!(Key::from_dom("\\"), Key::HintWindow);
        assert_eq!(Key::from_dom("Shift"), Key::Preview);
        assert_eq!(Key::from_dom("é"), Key::Other);
        for (symbol, digit) in ")!@#$%^&*(".chars().zip('0'..='9') {
            assert_eq!(Key::from_dom(&symbol.to_string()), Key::ShiftDigit(digit));
        }
    }

    #[test]
    fn ctrl_hint_commands_keep_working_in_both_modes() {
        let _guard = STATE_TEST.lock().unwrap();
        for search in [false, true] {
            let mut s = super::STATE.lock().unwrap();
            super::close(&mut s);
            s.open = true;
            s.wins = vec![Win::new(1, "Code".into(), "Editor".into())];
            s.wins[0].key = "c".into();
            s.active = Some(1);
            if search { super::open_search(&mut s); }
            drop(s);
            super::on_key(Key::Ctrl, true);
            for (key, scope) in [(Key::HintWindow, super::Scope::Window), (Key::HintApp, super::Scope::App)] {
                assert!(super::on_key(key, true));
                let mut s = super::STATE.lock().unwrap();
                assert!(s.edit.as_ref().is_some_and(|edit| edit.scope == scope && edit.id == 1));
                s.edit = None;
            }
            super::on_key(Key::Ctrl, false); // the Windows hook keeps Ctrl state across close
            super::close(&mut super::STATE.lock().unwrap());
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn native_search_query_updates_results_without_replaying_keystrokes() {
        let _guard = STATE_TEST.lock().unwrap();
        let mut s = super::STATE.lock().unwrap();
        super::close(&mut s);
        s.open = true;
        s.wins = vec![Win::new(1, "Code".into(), "Editor".into()), Win::new(2, "Console".into(), "Shell".into())];
        super::open_search(&mut s);
        drop(s);
        super::set_query("Console".into());
        {
            let s = super::STATE.lock().unwrap();
            let q = s.search.as_ref().unwrap();
            assert_eq!(q.query, "Console");
            assert_eq!(q.hits.len(), 1);
            assert_eq!(s.wins[q.hits[q.sel].0].id, 2);
        }
        super::set_query("no such window".into());
        assert!(super::STATE.lock().unwrap().search.as_ref().unwrap().hits.is_empty());
        super::close(&mut super::STATE.lock().unwrap());
    }

    #[test]
    fn activate_enter_cycles_like_alt_tab() {
        let _guard = STATE_TEST.lock().unwrap();
        let mut s = super::STATE.lock().unwrap();
        super::close(&mut s);
        s.open = true;
        s.activate_held = true;
        s.wins = (1..=3).map(|id| Win::new(id, "App".into(), format!("w{id}"))).collect();
        for (w, key) in s.wins.iter_mut().zip(["a", "s", "d"]) { w.key = key.into(); }
        s.active = Some(1);
        drop(s);
        let sel = || super::selection(&super::STATE.lock().unwrap());
        let mut press = |shift: bool| {
            super::STATE.lock().unwrap().preview_held = shift;
            assert!(super::on_key(Key::Enter, true));
            assert!(super::STATE.lock().unwrap().open, "Enter with Activate held never switches");
            sel()
        };
        assert_eq!(press(false), Some(2), "first Enter: the previous window");
        assert_eq!(press(false), Some(3));
        assert_eq!(press(false), Some(1), "wraps around");
        assert_eq!(press(true), Some(3), "Shift goes the other way");
        super::close(&mut super::STATE.lock().unwrap());
        super::STATE.lock().unwrap().open = true;
        super::STATE.lock().unwrap().wins = (1..=3).map(|id| { let mut w = Win::new(id, "App".into(), String::new()); w.key = format!("{id}"); w }).collect();
        super::STATE.lock().unwrap().active = Some(1);
        assert_eq!(press(true), Some(3), "first Shift+Enter: the oldest window");
        let mut s = super::STATE.lock().unwrap();
        s.activate_held = false;
        s.preview_held = false;
        super::close(&mut s);
    }

    #[test]
    fn partial_hints_prioritize_other_windows_but_ctrl_can_select_the_active_one() {
        let _guard = STATE_TEST.lock().unwrap();
        let mut s = super::STATE.lock().unwrap();
        super::close(&mut s);
        s.open = true;
        s.wins = vec![Win::new(1, "Floorp".into(), "Active".into()), Win::new(2, "Floorp".into(), "Other".into())];
        s.wins[0].key = "fl".into();
        s.wins[1].key = "fo".into();
        s.active = Some(1);
        drop(s);
        super::on_key(Key::Char('f'), true);
        {
            let s = super::STATE.lock().unwrap();
            assert_eq!(super::ordered_hints(&s).iter().map(|w| w.id).collect::<Vec<_>>(), vec![2, 1]);
            assert_eq!(super::selected_hint(&s), Some(2));
        }
        super::on_key(Key::Down, true);
        assert_eq!(super::selected_hint(&super::STATE.lock().unwrap()), Some(1));
        super::on_key(Key::Up, true);
        super::on_key(Key::Ctrl, true);
        assert_eq!(super::selected_hint(&super::STATE.lock().unwrap()), Some(1));
        let mut s = super::STATE.lock().unwrap();
        s.typed = "fl".into();
        s.selected = None;
        assert_eq!(super::selected_hint(&s), Some(1), "a fully typed hint can still choose the active window");
        s.ctrl_held = false;
        super::close(&mut s);
    }

    #[test]
    fn ctrl_selects_the_original_active_window_only_when_it_matches() {
        let _guard = STATE_TEST.lock().unwrap();
        let mut s = super::STATE.lock().unwrap();
        super::close(&mut s);
        s.open = true;
        s.wins = vec![Win::new(1, "Code".into(), "Editor".into()), Win::new(2, "Console".into(), "Shell".into())];
        s.wins[0].key = "x".into();
        s.wins[1].key = "y".into();
        s.active = Some(1);
        assert_eq!(super::selected_hint(&s), Some(2));
        drop(s);
        super::on_key(Key::Ctrl, true);
        assert_eq!(super::selected_hint(&super::STATE.lock().unwrap()), Some(1));
        super::on_key(Key::Ctrl, false);
        let mut s = super::STATE.lock().unwrap();
        super::open_search(&mut s);
        drop(s);
        super::on_key(Key::Ctrl, true);
        assert_eq!(super::STATE.lock().unwrap().search.as_ref().unwrap().sel, 0);
        super::on_key(Key::Ctrl, false);
        let mut s = super::STATE.lock().unwrap();
        let hits = super::rank(&s.wins, "Console");
        s.search = Some(super::Search { query: "Console".into(), sel: 0, hits });
        drop(s);
        super::on_key(Key::Ctrl, true);
        let mut s = super::STATE.lock().unwrap();
        let q = s.search.as_ref().unwrap();
        assert_eq!(s.wins[q.hits[q.sel].0].id, 2, "Ctrl must not select a window outside the results");
        s.ctrl_held = false;
        super::close(&mut s);
    }

    #[test]
    fn normal_arrows_select_only_matching_hints_and_clamp_at_the_ends() {
        let _guard = STATE_TEST.lock().unwrap();
        let mut s = super::STATE.lock().unwrap();
        super::close(&mut s);
        s.open = true;
        s.wins = vec![Win::new(1, "Code".into(), "Editor".into()), Win::new(2, "Console".into(), "Shell".into()), Win::new(3, "Discord".into(), "Chat".into())];
        for (win, hint) in s.wins.iter_mut().zip(["ca", "co", "d"]) { win.key = hint.into(); }
        assert_eq!(super::selected_hint(&s), Some(2), "nothing typed selects the previous window");
        drop(s);
        super::on_key(Key::Down, true);
        assert_eq!(super::selected_hint(&super::STATE.lock().unwrap()), Some(3));
        super::on_key(Key::Char('c'), true);
        assert_eq!(super::selected_hint(&super::STATE.lock().unwrap()), Some(1));
        super::on_key(Key::Down, true);
        super::on_key(Key::Down, true);
        assert_eq!(super::selected_hint(&super::STATE.lock().unwrap()), Some(2));
        super::on_key(Key::Up, true);
        super::on_key(Key::Up, true);
        assert_eq!(super::selected_hint(&super::STATE.lock().unwrap()), Some(1));
        super::on_key(Key::Back, true);
        let mut s = super::STATE.lock().unwrap();
        assert_eq!(s.typed, "");
        assert_eq!(super::selected_hint(&s), Some(2));
        s.wins.clear();
        drop(s);
        super::on_key(Key::Down, true);
        let mut s = super::STATE.lock().unwrap();
        assert_eq!(super::selected_hint(&s), None);
        super::close(&mut s);
    }

    #[test]
    fn shift_previews_defer_hints_and_backspace_restores_the_prefix() {
        let _guard = STATE_TEST.lock().unwrap();
        let mut s = super::STATE.lock().unwrap();
        super::close(&mut s);
        s.open = true;
        s.wins = vec![Win::new(1, "Code".into(), "Editor".into()), Win::new(2, "Console".into(), "Terminal".into())];
        s.wins[0].key = "c2".into();
        s.wins[1].key = "co".into();
        drop(s);
        super::on_key(Key::Preview, true);
        super::on_key(Key::Char('c'), true);
        super::on_key(Key::Char('c'), false);
        assert!(super::STATE.lock().unwrap().preview_held);
        assert_eq!(super::unique_hint(&super::STATE.lock().unwrap().wins, "c"), None);
        super::on_key(Key::from_dom("@"), true);
        {
            let s = super::STATE.lock().unwrap();
            assert!(s.open);
            assert_eq!(s.typed, "c2");
            assert_eq!(super::unique_hint(&s.wins, &s.typed), Some(1));
        }
        super::on_key(Key::Back, true);
        assert_eq!(super::STATE.lock().unwrap().typed, "c");
        super::on_key(Key::Char('o'), true);
        {
            let s = super::STATE.lock().unwrap();
            assert!(s.open && s.preview_held);
            assert_eq!(s.typed, "co", "further letters must keep narrowing while Shift is held");
        }
        super::on_key(Key::Back, true);
        super::on_key(Key::Preview, false);
        let mut s = super::STATE.lock().unwrap();
        assert!(s.open, "releasing Shift must not focus an ambiguous hint");
        assert!(!s.preview_held);
        super::open_search(&mut s);
        drop(s);
        super::on_key(Key::Preview, true);
        super::on_key(Key::from_dom("@"), true);
        let mut s = super::STATE.lock().unwrap();
        assert_eq!(s.search.as_ref().unwrap().query, "", "shifted digits must not change search input");
        super::close(&mut s);
    }

    #[test]
    fn slash_opens_search_from_hint_mode() {
        let _guard = STATE_TEST.lock().unwrap();
        let mut s = super::STATE.lock().unwrap();
        super::close(&mut s);
        s.open = true;
        drop(s);
        assert!(super::on_key(Key::Slash, true));
        assert!(super::STATE.lock().unwrap().search.is_some());
        assert!(super::on_key(Key::Slash, true), "swallowed in search too");
        let mut s = super::STATE.lock().unwrap();
        assert_eq!(s.search.as_ref().unwrap().query, "");
        super::close(&mut s);
    }

    #[test]
    fn space_is_enter_in_hint_mode() {
        let _guard = STATE_TEST.lock().unwrap();
        let mut s = super::STATE.lock().unwrap();
        super::close(&mut s);
        s.open = true;
        drop(s);
        assert!(super::on_key(Key::Char(' '), true), "Space is swallowed like Enter");
        let mut s = super::STATE.lock().unwrap();
        assert_eq!(s.typed, "", "Space is not typed as a hint");
        super::close(&mut s);
    }

    #[test]
    fn ctrl_p_pins_previews_and_other_ctrl_keys_pass_through() {
        let _guard = STATE_TEST.lock().unwrap();
        let mut s = super::STATE.lock().unwrap();
        super::close(&mut s);
        s.open = true;
        s.wins = vec![Win::new(1, "Code".into(), "Editor".into()), Win::new(2, "Paint".into(), "Art".into())];
        s.wins[0].key = "c".into();
        s.wins[1].key = "p".into();
        drop(s);
        super::on_key(Key::Ctrl, true);
        assert!(super::on_key(Key::Char('p'), true), "Ctrl+P is ours");
        assert!(!super::on_key(Key::Char('c'), true), "Ctrl+C goes to the app");
        super::on_key(Key::Ctrl, false);
        let mut s = super::STATE.lock().unwrap();
        assert!(s.open && s.previews_pinned, "pinning previews doesn't jump to the P hint");
        s.previews_pinned = false;
        super::close(&mut s);
    }

    #[test]
    fn delete_needs_a_second_press_and_other_keys_cancel_it() {
        let _guard = STATE_TEST.lock().unwrap();
        let mut s = super::STATE.lock().unwrap();
        super::close(&mut s);
        s.open = true;
        s.wins = vec![Win::new(1, "Code".into(), "Editor".into()), Win::new(2, "Paint".into(), "Art".into())];
        s.wins[0].key = "c".into();
        s.wins[1].key = "p".into();
        drop(s);
        super::on_key(Key::Delete, true);
        assert_eq!(super::STATE.lock().unwrap().closing, Some(2), "first Del only arms");
        assert!(super::on_key(Key::Esc, true));
        {
            let s = super::STATE.lock().unwrap();
            assert!(s.open && s.closing.is_none(), "Esc cancels the close, not the switcher");
            assert_eq!(s.wins.len(), 2);
        }
        super::on_key(Key::Delete, true);
        super::on_key(Key::Down, true);
        assert!(super::STATE.lock().unwrap().closing.is_none(), "moving disarms");
        let mut s = super::STATE.lock().unwrap();
        super::close(&mut s);
    }

    #[test]
    fn right_shift_toggles_search_mode() {
        let _guard = STATE_TEST.lock().unwrap();
        let mut s = super::STATE.lock().unwrap();
        super::close(&mut s);
        s.open = true;
        drop(s);
        super::on_key(Key::Search, true);
        super::on_key(Key::Search, true); // key repeat must not toggle back
        assert!(super::STATE.lock().unwrap().search.is_some(), "Right Shift enters search");
        super::on_key(Key::Search, false);
        super::on_key(Key::Search, true);
        super::on_key(Key::Search, false);
        let mut s = super::STATE.lock().unwrap();
        assert!(s.open && s.search.is_none(), "pressing it again goes back to hints");
        assert!(!s.preview_held);
        super::close(&mut s);
    }

    #[test]
    fn hints_page_lists_saved_then_open_apps_and_checks_new_hints() {
        let _guard = STATE_TEST.lock().unwrap();
        let mut s = super::STATE.lock().unwrap();
        super::close(&mut s);
        let saved = std::mem::replace(&mut s.app_hints, [("vivaldi".to_string(), "b".to_string()), ("slack".to_string(), "sl".to_string())].into());
        drop(s);
        let open = vec![Win::new(1, "Vivaldi".into(), "a".into()), Win::new(2, "Code".into(), "b".into()), Win::new(3, "Vivaldi".into(), "c".into())];
        let apps = super::hint_apps(open);
        let row = |app: &str| apps.iter().find(|a| a.app == app).unwrap();
        assert!(row("vivaldi").saved && row("vivaldi").windows == 2 && row("vivaldi").name == "Vivaldi");
        assert!(row("slack").saved && row("slack").windows == 0 && row("slack").icon.is_none(), "saved but not running");
        assert!(!row("code").saved && !row("code").hint.is_empty(), "open apps show their automatic hint");
        assert_eq!(apps.iter().filter(|a| a.saved).count(), 2);
        assert!(super::check_app_hint("Code", "ba").is_some(), "B (Vivaldi) rules out BA");
        assert!(super::check_app_hint("Code", "s").is_some(), "S would be a prefix of SL");
        assert!(super::check_app_hint("Code", "co!").is_some(), "letters and digits only");
        assert!(super::check_app_hint("Code", "co").is_none());
        assert!(super::check_app_hint("Vivaldi", "bv").is_none(), "an app's own hint doesn't block changing it");
        super::STATE.lock().unwrap().app_hints = saved;
    }

    #[test]
    fn close_button_needs_two_clicks_and_selects_its_row() {
        let _guard = STATE_TEST.lock().unwrap();
        let mut s = super::STATE.lock().unwrap();
        super::close(&mut s);
        s.open = true;
        s.wins = vec![Win::new(1, "Code".into(), "Editor".into()), Win::new(2, "Paint".into(), "Art".into()), Win::new(3, "Mail".into(), "Inbox".into())];
        for (win, hint) in s.wins.iter_mut().zip(["c", "p", "m"]) { win.key = hint.into(); }
        drop(s);
        super::press("search");
        super::close_window(2);
        {
            let s = super::STATE.lock().unwrap();
            assert_eq!(s.closing, Some(2), "the first click only arms");
            let q = s.search.as_ref().unwrap();
            assert_eq!(s.wins[q.hits[q.sel].0].id, 2, "the armed row is selected, so Del confirms it");
        }
        super::STATE.lock().unwrap().closing = None;
        super::press("search");
        super::press("pin");
        let mut s = super::STATE.lock().unwrap();
        assert!(s.open && s.search.is_none() && s.previews_pinned);
        s.previews_pinned = false;
        super::close(&mut s);
    }

    #[test]
    fn alt_h_hides_windows_from_now_on() {
        let _guard = STATE_TEST.lock().unwrap();
        let before = crate::settings::get();
        let mut s = super::STATE.lock().unwrap();
        super::close(&mut s);
        s.open = true;
        s.wins = vec![Win::new(1, "Code".into(), "Editor".into()), Win::new(2, "Steam".into(), "Friends".into()), Win::new(3, "Steam".into(), "Store".into())];
        for (win, hint) in s.wins.iter_mut().zip(["c", "s1", "s2"]) { win.key = hint.into(); }
        s.active = Some(1);
        drop(s);
        super::on_key(Key::Alt, true);
        assert!(super::on_key(Key::Char('h'), true), "Alt+H is ours");
        super::on_key(Key::Alt, false);
        {
            let s = super::STATE.lock().unwrap();
            assert!(s.open);
            assert_eq!(s.wins.iter().map(|w| w.id).collect::<Vec<_>>(), vec![1, 3], "only the selected Steam window goes");
        }
        assert_eq!(crate::settings::get().hidden, vec![crate::settings::Hidden { app: "Steam".into(), title: Some("Friends".into()) }]);
        let later = vec![Win::new(4, "Steam".into(), "Friends".into()), Win::new(5, "Steam".into(), "Store".into())];
        assert_eq!(super::without_hidden(later.clone()).iter().map(|w| w.id).collect::<Vec<_>>(), vec![5], "still hidden next time");
        super::hide_window(3, true);
        assert_eq!(super::STATE.lock().unwrap().wins.len(), 1, "Shift+click hides every Steam window");
        assert!(super::without_hidden(later).is_empty());
        let mut s = super::STATE.lock().unwrap();
        s.wins = vec![Win::new(1, "Code".into(), "Editor".into()), Win::new(6, "Mail".into(), "Inbox".into())];
        s.active = Some(2);
        assert_eq!(super::selected_hint(&s), Some(1), "with the active window hidden, the first row is the previous one");
        super::close(&mut s);
        crate::settings::set(before);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn hiding_resets_modifiers_without_a_global_hook() {
        let _guard = STATE_TEST.lock().unwrap();
        let mut s = super::STATE.lock().unwrap();
        s.alt_held = true;
        s.alt_swallowed = true;
        s.ctrl_held = true;
        s.search_held = true;
        super::close(&mut s);
        assert!(!s.alt_held && !s.alt_swallowed);
        assert!(!s.ctrl_held && !s.search_held);
    }
}
