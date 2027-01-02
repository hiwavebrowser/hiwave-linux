//! The RustKit page view's tabs: which page a view goes to, what becomes of a page's request for another tab, and the
//! tab that shows. macOS has these functions in its `main.rs`, and this is their text; the Linux `main.rs` also runs the
//! WebKit view, which keeps its own way.

use std::sync::{Arc, Mutex};

use tracing::{error, info, warn};
use wry::Rect;

use crate::address_bar::{self, claim_view};
use crate::chrome_ui::{ChromeUi, ChromeView};
use crate::content_webview_trait::ContentWebViewOps;
use crate::webview::IWebContent as _;
use crate::webview_rustkit::{ContentShield, RustKitView};
use crate::{
    crash_reports, ipc, ipc_cmd, is_about_url, is_new_tab_url, is_report_url, page_close, sync_shield_to_chrome, tab_views,
    AppState, IpcMessage, NavInitiator, UnifiedContentWebView, UserEvent, ABOUT_HTML, ABOUT_URL, CRASH_REPORT_URL, NEW_TAB_URL,
    REPORT_URL,
};

thread_local! {
    static LAST_CONTENT_RECT: std::cell::Cell<Option<Rect>> = const { std::cell::Cell::new(None) };
}

/// The layout put the page column here.
pub(crate) fn note_content_rect(rect: Rect) {
    LAST_CONTENT_RECT.with(|r| r.set(Some(rect)));
}

/// The start page, which is the About page here.
pub(crate) fn about_html() -> &'static str {
    ABOUT_HTML
}

fn load_new_tab(content: &impl ContentWebViewOps) {
    let _ = content.load_html(about_html());
}

fn load_about_page(content: &impl ContentWebViewOps) {
    let _ = content.load_html(about_html());
}

pub(crate) fn load_report_page(content: &impl ContentWebViewOps) {
    let _ = content.load_internal_page(&crate::report_page_html());
}

/// The document an `about:blank` navigation shows.
pub(crate) const BLANK_HTML: &str = "<html><head></head><body></body></html>";

/// What Cmd+L (the Focus Address Bar menu item) and a new tab run in the
/// chrome.
pub(crate) const FOCUS_ADDRESS_BAR_JS: &str =
    "document.getElementById('urlInput').focus(); document.getElementById('urlInput').select();";

/// What a tab switch to a page, or the person's own navigation, runs in the chrome: the address bar drops
/// what was typed and lets go of the focus, and shows the page's URL (the
/// state this turn sent, `updateUrl`, which a focused, edited bar skips).
pub(crate) const RELEASE_ADDRESS_BAR_JS: &str = "(function () { var u = document.getElementById('urlInput'); \
     urlInputEdited = false; if (document.activeElement === u) u.blur(); u.value = urlBarPageUrl; })();";

/// What [`navigate_content`] did with a navigation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NavOutcome {
    /// The tab's page was replaced (or the request was a no-op as before).
    Followed,
    /// Not followed: the tab keeps its page, as in Chrome.
    Refused,
}

/// The page column's rect from the last layout, if there was one.
pub(crate) fn last_content_rect() -> Option<Rect> {
    LAST_CONTENT_RECT.with(|r| r.get())
}

/// The active tab's model URL, when `url` parses.
pub(crate) fn set_active_tab_url(state: &Arc<Mutex<AppState>>, url: &str) {
    if let Ok(mut s) = state.lock() {
        if let Some(tab_id) = s.shell.get_active_tab().map(|tab| tab.id) {
            s.pending_urls.remove(&tab_id);
            if let Ok(parsed_url) = url::Url::parse(url) {
                let _ = s.shell.update_tab_url(tab_id, parsed_url);
            }
        }
    }
}

/// The address bar's URL (CH3.A10: coalesced per turn, see `chrome_state`).
pub(crate) fn chrome_url(chrome: &impl ChromeUi, url: &str) {
    chrome.send_state("url", serde_json::to_string(url).unwrap_or_default());
}

/// The active tab's title.
pub(crate) fn chrome_title(chrome: &impl ChromeUi, title: &str) {
    chrome.send_state("title", serde_json::to_string(title).unwrap_or_default());
}

/// The loading bar.
pub(crate) fn chrome_loading(chrome: &impl ChromeUi, loading: bool) {
    chrome.send_state("loading", loading.to_string());
}

/// The back and forward buttons.
pub(crate) fn chrome_nav_state(chrome: &impl ChromeUi, can_go_back: bool, can_go_forward: bool) {
    chrome.send_state("nav", format!("[{can_go_back},{can_go_forward}]"));
}

/// MULTI-VIEW-TABS: the find bar's count and query from the shown tab's
/// answer (`None`: no matches to show).
pub(crate) fn chrome_find_state(chrome: &impl ChromeUi, state: Option<&tab_views::FindState>) {
    let json = find_state_json(state);
    let _ = chrome.eval(&format!("if(window.hiwaveChrome) {{ hiwaveChrome.updateFindState({json}); }}"));
}

/// MULTI-VIEW-TABS: the find bar as the shown tab left it: open with its
/// query and count, or closed (section 4.4).
pub(crate) fn chrome_find_bar(chrome: &impl ChromeUi, state: Option<&tab_views::FindState>) {
    let json = find_state_json(state);
    let _ = chrome.eval(&format!(
        "if(window.hiwaveChrome && hiwaveChrome.showFindForTab) {{ hiwaveChrome.showFindForTab({json}); }}"
    ));
}

pub(crate) fn find_state_json(state: Option<&tab_views::FindState>) -> serde_json::Value {
    state.map_or(serde_json::Value::Null, |s| {
        serde_json::json!({ "query": s.query, "count": s.count, "index": s.index, "case_sensitive": s.case_sensitive })
    })
}

/// Whether `url` names one of the browser's own pages: the `hiwave:`
/// scheme in any case, read as the URL parser reads it (leading spaces and
/// embedded tabs or newlines ignored).
pub(crate) fn is_internal_page_url(url: &str) -> bool {
    url::Url::parse(url).is_ok_and(|u| u.scheme() == "hiwave")
        || url.trim().to_ascii_lowercase().starts_with("hiwave:")
}

/// The tab's page goes to `url` (the `UserEvent::Navigate` handler): the
/// browser's own pages by name, anything else as a web URL, a host or a
/// search. A page's own navigation (`NavInitiator::Page`) does not open a
/// browser page.
pub(crate) fn navigate_content(
    url: String,
    initiator: NavInitiator,
    state: &Arc<Mutex<AppState>>,
    content: &impl ContentWebViewOps,
    chrome: &impl ChromeUi,
) -> NavOutcome {
    if matches!(initiator, NavInitiator::Page | NavInitiator::OtherApp) && is_internal_page_url(&url) {
        // As Chrome with `chrome://` from a web page: the page stays, and
        // its console says so.
        info!(url = %crate::page_url_for_log(&url), "Not following a page's navigation to a browser page");
        content.report_console_error(&format!("Not allowed to load local resource: {url}"));
        return NavOutcome::Refused;
    }
    info!("Navigating content to: {}", crate::page_url_for_log(&url));
    let claimed = claim_view(state, content);
    let parsed = url::Url::parse(&url).ok();
    if parsed.as_ref().is_some_and(|u| u.scheme() == "data") {
        // Not the new tab page, and not followed: Chrome does not navigate a
        // tab's top frame to a page's `data:` URL. (One typed in the address
        // bar needs the navigation's initiator to tell apart.)
        info!(url = %crate::page_url_for_log(&url), "Not navigating the tab to a data URL");
        if claimed {
            let _ = content.load_html(BLANK_HTML);
        }
        return NavOutcome::Refused;
    }
    if let Some(blank) = parsed.filter(|u| u.scheme() == "about" && u.path().eq_ignore_ascii_case("blank")) {
        // An empty document at about:blank, as in Chrome; not the new tab
        // page. `about:BLANK` is about:blank too, written that way.
        let blank = url::Url::parse(&format!("about:blank{}", &blank.as_str()["about:".len() + blank.path().len()..]))
            .unwrap_or(blank);
        set_active_tab_url(state, blank.as_str());
        let _ = content.load_html(BLANK_HTML);
        chrome_url(chrome, blank.as_str());
        return NavOutcome::Followed;
    }
    if url == NEW_TAB_URL {
        set_active_tab_url(state, NEW_TAB_URL);
        load_new_tab(content);
        chrome_url(chrome, "");
        sync_shield_to_chrome(state, chrome);
    } else if is_about_url(&url) {
        // Update tab URL BEFORE loading the about page
        // This prevents the data URL from overwriting the tab URL
        set_active_tab_url(state, ABOUT_URL);
        load_about_page(content);
        chrome_url(chrome, ABOUT_URL);
    } else if is_report_url(&url) {
        // Update tab URL BEFORE loading the report page
        set_active_tab_url(state, REPORT_URL);
        load_report_page(content);
        chrome_url(chrome, REPORT_URL);
    } else if url == CRASH_REPORT_URL {
        set_active_tab_url(state, CRASH_REPORT_URL);
        let dir = state.lock().map(|s| crash_reports::dir(&s.config.data_dir)).unwrap_or_default();
        let _ = content.load_html(&crash_reports::page(&hiwave_crash::Reports::open(&dir)));
        chrome_url(chrome, CRASH_REPORT_URL);
    } else if !url.starts_with("about:") && !url.starts_with("hiwave://") {
        // Skip about: URLs (about:blank, about:srcdoc, etc.)
        // Skip hiwave:// protocol URLs (handled above if recognized, otherwise ignore)
        let full_url = if url.starts_with("http://") || url.starts_with("https://") {
            url
        } else if url.contains('.') {
            format!("https://{}", url)
        } else {
            format!("https://duckduckgo.com/?q={}", urlencoding::encode(&url))
        };
        // The tab's URL is its document's, and stays so until this page
        // replaces it. A view that has just become the tab's has no document:
        // the tab is at the address it goes to. In a page the user left from
        // the browser's UI the bar alone shows where to, meanwhile.
        if claimed {
            set_active_tab_url(state, &full_url);
        }
                if initiator == NavInitiator::Browser {
            content.load_asked_by(&full_url, rustkit_engine::AskedBy::User);
        }
        let loaded = content.load_url(&full_url, initiator);
        match &loaded {
            // At once: the page's thread may be busy with the page it leaves.
            Ok(()) => chrome_loading(chrome, true),
            Err(e) => error!("Failed to navigate: {}", e),
        }
        let shown = state.lock().ok().and_then(|mut s| {
            let tab = s.shell.get_active_tab()?.id;
            s.pending_urls.remove(&tab);
            if loaded.is_ok() && initiator != NavInitiator::Page && !claimed {
                s.pending_urls.insert(tab, full_url.clone());
            }
            s.shell.get_tab(tab).map(|tab| s.shown_url(tab))
        });
        if let Some(shown) = shown {
            chrome_url(chrome, &shown);
        }
    } else if claimed {
        // Nothing to load, but the view has left the other tab's page.
        let _ = content.load_html(BLANK_HTML);
    }
    NavOutcome::Followed
}

/// `UserEvent::Navigate` as the event loop handles it: the shown tab's view is the one that loads
/// (MULTI-VIEW-TABS), then the content view navigates. The first one at startup is the restored
/// session's tab.
pub(crate) fn on_navigate(
    views: &std::cell::RefCell<tab_views::TabViews>,
    url: String,
    initiator: NavInitiator,
    state: &Arc<Mutex<AppState>>,
    content: &impl ContentWebViewOps,
    chrome: &impl ChromeUi,
) -> NavOutcome {
    // Bound first: an `if let` scrutinee's `Ref` lives through its block, and `borrow_mut` in
    // it panicked on the first navigation (the restored tab), flag off or on (#1842 batch 208).
    let shown = views.borrow().active_tab();
    if let Some(tab) = shown {
        views.borrow_mut().mark_loaded(tab);
    }
    // A form's POST to the new tab this load is (WINDOW-OPEN, VIEW-PER-TAB). The tab is the
    // shell's active one: the views' own `active_tab` is not kept with one shared view (#2170 R2).
    let tab = state.lock().ok().and_then(|s| s.shell.get_active_tab().map(|t| t.id));
    views.borrow_mut().arm_open_post_for(tab, &url);
    navigate_content(url, initiator, state, content, chrome)
}

/// [`on_navigate`] for `UserEvent::Navigate`. Where the person sent the tab themselves (Return in the address bar, a
/// bookmark), the page takes the keyboard, as in Chrome: what they type next is for it. Not on the start page, whose
/// address bar has it.
pub(crate) fn on_navigate_event(
    views: &std::cell::RefCell<tab_views::TabViews>,
    url: String,
    initiator: NavInitiator,
    state: &Arc<Mutex<AppState>>,
    content: &impl ContentWebViewOps,
    chrome: &impl ChromeUi,
) {
    let to_page = initiator == NavInitiator::Browser && !is_new_tab_url(&url);
    if on_navigate(views, url, initiator, state, content, chrome) == NavOutcome::Followed && to_page {
        address_bar::page_takes_keyboard(content, chrome);
    }
}

/// `UserEvent::NavigateTab`: the new tab loads its URL if it is still the one shown; otherwise it
/// loads when selected ([`on_show_selected_tab`]), its POST waiting for it.
pub(crate) fn on_navigate_tab(
    views: &std::cell::RefCell<tab_views::TabViews>,
    tab: u64,
    url: String,
    initiator: NavInitiator,
    state: &Arc<Mutex<AppState>>,
    content: &impl ContentWebViewOps,
    chrome: &impl ChromeUi,
) -> Option<NavOutcome> {
    if !tab_is_shown(state, tab) {
        info!(url = %crate::page_url_for_log(&url), "New tab not shown: it loads when selected");
        return None;
    }
    // The person's: a page opens a tab only on a click ([`rustkit_engine::Engine::take_open_requests`]),
    // and a link from another app is theirs too.
    content.load_asked_by(&url, rustkit_engine::AskedBy::User);
    Some(on_navigate(views, url, initiator, state, content, chrome))
}

/// Whether `tab` is the active tab: a `NavigateTab` for any other goes nowhere.
pub(crate) fn tab_is_shown(state: &Arc<Mutex<AppState>>, tab: u64) -> bool {
    state.lock().ok().and_then(|s| s.shell.get_active_tab().map(|t| t.id.0)) == Some(tab)
}

/// `UserEvent::ShowSelectedTab` on macOS, both modes: a tab with a live view of its own is shown
/// as it was (MULTI-VIEW-TABS); a load of the tab takes the form's POST waiting for it.
pub(crate) fn on_show_selected_tab(
    views: &std::cell::RefCell<tab_views::TabViews>,
    state: &Arc<Mutex<AppState>>,
    content: &UnifiedContentWebView,
    chrome: &impl ChromeUi,
    id: u64,
) {
    let tab = hiwave_core::types::TabId(id);
    if views.borrow().per_tab() {
        show_selected_tab_view(state, content, chrome, id, |url| {
            if views.borrow_mut().take_fresh(tab) {
                views.borrow_mut().arm_open_post_for(Some(tab), url);
                return false;
            }
            show_live_tab(url, state, content, chrome);
            true
        });
        // Each tab's own find bar (section 4.4).
        chrome_find_bar(chrome, views.borrow().find_state(tab));
    } else {
        show_selected_tab_view(state, content, chrome, id, |url| {
            views.borrow_mut().arm_open_post_for(Some(tab), url);
            false
        });
    }
}

pub(crate) fn show_selected_tab_view(
    state: &Arc<Mutex<AppState>>,
    content: &impl ContentWebViewOps,
    chrome: &impl ChromeUi,
    id: u64,
    live: impl FnOnce(&str) -> bool,
) {
    // An intervening shortcut or close may already have selected another tab.
    let url = state.lock().ok().and_then(|mut s| s.take_selected_tab_url(id));
    let Some(url) = url else {
        return;
    };
    let new_tab_page = url == NEW_TAB_URL;
    if live(&url) {
        info!("Activated tab: TabId({id}) (live)");
    } else {
        info!("Activated tab: TabId({id}) (loading {})", crate::page_url_for_log(&url));
        if navigate_content(url, NavInitiator::Shown, state, content, chrome) != NavOutcome::Followed {
            return;
        }
    }
    if new_tab_page {
        let _ = chrome.eval(FOCUS_ADDRESS_BAR_JS);
        chrome.take_keyboard();
    } else {
        address_bar::page_takes_keyboard(content, chrome);
    }
}

/// MULTI-VIEW-TABS: the chrome for a tab shown with its live view (no
/// load): its address, title and back/forward state, as a load would have
/// left them.
pub(crate) fn show_live_tab(url: &str, state: &Arc<Mutex<AppState>>, content: &UnifiedContentWebView, chrome: &impl ChromeUi) {
    let UnifiedContentWebView::RustKit(view) = content else { return };
    let shown = if url == NEW_TAB_URL { "" } else { url };
    info!(url = %crate::page_url_for_log(url), "Showing the tab's live view (no reload)");
    chrome_url(chrome, shown);
    let title = state.lock().ok().and_then(|s| s.shell.get_active_tab().and_then(|t| t.title.clone()));
    if let Some(title) = title {
        chrome_title(chrome, &title);
    }
    chrome_nav_state(chrome, view.can_go_back(), view.can_go_forward());
    chrome_loading(chrome, view.page_loading());
    if let Ok(mut s) = state.lock() {
        s.set_page_blocked(view.blocked_on_page());
    }
    sync_shield_to_chrome(state, chrome);
}

/// `UserEvent::NewTab` as the event loop handles it: the shown tab's view loads the start page.
pub(crate) fn on_new_tab(
    views: &std::cell::RefCell<tab_views::TabViews>,
    state: &Arc<Mutex<AppState>>,
    content: &impl ContentWebViewOps,
    chrome: &impl ChromeUi,
) {
    // Bound first: an `if let` scrutinee's `Ref` lives through its block, and `borrow_mut` in
    // it panicked on the first navigation (the restored tab), flag off or on (#1842 batch 208).
    let shown = views.borrow().active_tab();
    if let Some(tab) = shown {
        views.borrow_mut().mark_loaded(tab);
    }
    open_new_tab_page(state, content, chrome);
}

/// A new tab (`UserEvent::NewTab`: Cmd+T, the + button, the command
/// palette): the start page in the content view and an empty address bar
/// that has the keyboard, as Chrome focuses the new tab's omnibox. Without
/// the keyboard, a URL typed after Cmd+T went to the start page when the
/// page had held the keyboard, and nothing loaded (NEWTAB-URL-NO-LOAD).
pub(crate) fn open_new_tab_page(state: &Arc<Mutex<AppState>>, content: &impl ContentWebViewOps, chrome: &impl ChromeUi) {
    info!("New tab - navigating to start page");
    claim_view(state, content);
    load_new_tab(content);
    chrome_url(chrome, "");
    sync_shield_to_chrome(state, chrome);
    let _ = chrome.eval(FOCUS_ADDRESS_BAR_JS);
    chrome.take_keyboard();
}

/// WINDOW-OPEN, as the event loop handles a page's `open` request: the tab it makes, if any, and
/// the form's POST that tab owns from here (`TabViews::note_open_request`).
pub(crate) fn on_open_request(
    views: &std::cell::RefCell<tab_views::TabViews>,
    state: &Arc<Mutex<AppState>>,
    opener: &RustKitView,
    open: &rustkit_engine::OpenRequest,
) -> Option<hiwave_core::types::TabId> {
    let tab = open_page_tab(state, &open.url);
    if let Some(tab) = tab {
        rustkit_engine::note_opened_tab(tab.0, &open.url, open.from.as_ref());
        // WINDOW-CLOSE: its page may close it. Not a tab from another app's link (`open_external_url`).
        if let Ok(mut s) = state.lock() {
            s.opened_by_page.insert(tab);
        }
    }
    views.borrow_mut().note_open_request(opener, open, tab);
    tab
}

/// WINDOW-OPEN: open a tab the page asked for (`window.open`, a link or form with
/// another target) as a new, active tab of the active workspace, the way the WebKit
/// view's new-window handler does. Only `http(s)` and `about:blank`: the browser's own
/// pages open from its UI only, and `javascript:`/`data:` do not become tabs. The
/// caller syncs the chrome and navigates the content view there. The tab made, if one was.
pub(crate) fn open_page_tab(state: &Arc<Mutex<AppState>>, url: &str) -> Option<hiwave_core::types::TabId> {
    let allowed = url == "about:blank"
        || url::Url::parse(url).is_ok_and(|u| matches!(u.scheme(), "http" | "https"));
    if !allowed {
        return None;
    }
    let before = state.lock().ok().and_then(|s| s.shell.get_active_tab().map(|t| t.id));
    let tab = match ipc::commands::handle_message(state, IpcMessage::CreateTab { url: Some(url.to_string()) }) {
        ipc::IpcResponse::Success { data } => data["tab_id"]
            .as_str()
            .and_then(|id| id.parse().ok())
            .map(hiwave_core::types::TabId),
        _ => None,
    }?;
    if let (Some(before), Ok(mut s)) = (before, state.lock()) {
        s.opened_from.insert(tab, before);
    }
    Some(tab)
}

/// The answer to one message from the report page in the content view
/// ([`load_report_page`]), as the page's `hiwave-response` detail: its
/// three reads (today, this week, this month). Every other command gets an
/// error and is not run.
pub(crate) fn internal_page_read(state: &Arc<Mutex<AppState>>, body: &str) -> String {
    let response = match serde_json::from_str::<IpcMessage>(body) {
        Ok(msg @ (IpcMessage::GetTodayStats | IpcMessage::GetWeeklyReport | IpcMessage::GetMonthlyReport)) => {
            ipc::commands::handle_message(state, msg)
        }
        _ => {
            info!(cmd = %ipc_cmd(body), len = body.len(), "Report page: command not served");
            ipc::IpcResponse::error("Not available on this page")
        }
    };
    serde_json::to_string(&response).unwrap_or_else(|_| "null".to_string())
}

/// Answer what the report page in the content view posted since the last
/// turn ([`internal_page_read`]).
pub(crate) fn serve_internal_page_reads(view: &RustKitView, state: &Arc<Mutex<AppState>>) {
    for (nav_id, body) in view.take_internal_reads() {
        view.answer_internal_read(nav_id, internal_page_read(state, &body));
    }
}

/// MULTI-VIEW-TABS: one turn for a tab's page that is not shown. Its
/// reports go to its own tab; a navigation its script starts is followed
/// for web URLs only (VT1). Nothing is drawn. An inline page
/// (`HIWAVE_CONTENT_THREAD=0`) loads a slice per wake and runs its timers
/// once per `BACKGROUND_TURN`; a content-thread page runs itself.
pub(crate) fn pump_background_tab(
    tab: hiwave_core::types::TabId,
    view: &RustKitView,
    inline: bool,
    now: std::time::Instant,
    views: &std::cell::RefCell<tab_views::TabViews>,
    state: &Arc<Mutex<AppState>>,
    proxy: &tao::event_loop::EventLoopProxy<UserEvent>,
) {
    let turned = if inline {
        if view.step_load() {
            return;
        }
        let due = views.borrow_mut().background_turn_due(tab, now);
        if due {
            view.process_events();
        }
        due
    } else {
        view.process_events();
        true
    };
    // WINDOW-CLOSE: a background page may close its own tab too (an inline one only on its turn).
    if turned {
        if let Some(script) = page_close::turn(view, Some(tab.0), state) {
            let _ = proxy.send_event(UserEvent::EvaluateScript(script));
        }
    }
    if let Some((url, _)) = view.take_script_navigation() {
        if url.starts_with("http://") || url.starts_with("https://") {
            // NAV-FORMS: what asked, as for the shown view's script navigations.
            info!(
                ?tab,
                url = %crate::page_url_for_log(&url),
                initiator = %view.script_navigation_initiator(),
                "Background tab navigation"
            );
            let _ = view.wry_load_url_by(&url, NavInitiator::Page);
        } else {
            info!(?tab, url = %crate::page_url_for_log(&url), "Background tab navigation not followed (VT1: web URLs only)");
        }
    }
    let updates = view.take_chrome_updates();
    if updates.url.is_some() || updates.title.is_some() || updates.settled {
        let _ = proxy.send_event(UserEvent::TabPageUpdate { tab: tab.0, url: updates.url, title: updates.title, settled: updates.settled });
    }
    if let Some(url) = updates.finished {
        let _ = proxy.send_event(UserEvent::RecordVisit { url });
    }
}

/// MULTI-VIEW-TABS: bring the shown view in line with the shell's active tab
/// (a new view for a tab seen first, show and hide, drop the views of closed
/// tabs) and give the view on screen. With the flag off, the one view.
pub(crate) fn reconcile_tab_views(
    views: &std::cell::RefCell<tab_views::TabViews>,
    state: &Arc<Mutex<AppState>>,
    make: impl FnOnce() -> Option<Arc<UnifiedContentWebView>>,
    chrome: &impl ChromeUi,
) -> Arc<UnifiedContentWebView> {
    let mut views = views.borrow_mut();
    if !views.per_tab() {
        // A form's POST waiting for a tab closed first goes with it (#2170 R2).
        if let Ok(s) = state.lock() {
            views.retain_posts(|tab| s.shell.get_tab(tab).is_some());
        }
        return views.active_content();
    }
    let Ok(s) = state.lock() else {
        return views.active_content();
    };
    let active = s.shell.get_active_tab().map(|tab| tab.id);
    let closed = if let Some(tab) = active {
        if let tab_views::Activation::Shown { load } = views.activate(tab, make) {
            let content = views.active_content();
            if let Some(rect) = last_content_rect() {
                let _ = content.set_bounds(rect);
            }
            chrome.keep_on_top();
            info!(?tab, load, live = views.live_count(), "Tab view shown");
        }
        views.retain(|id| s.shell.get_tab(id).is_some())
    } else {
        let emptied = views.active_tab().is_some();
        let closed = views.clear_active(|id| s.shell.get_tab(id).is_some(), make);
        if emptied {
            chrome.keep_on_top();
        }
        closed
    };
    drop(s);
    if !closed.is_empty() {
        info!(?closed, live = views.live_count(), "Tab views dropped");
    }
    views.active_content()
}

/// MULTI-VIEW-TABS: a new tab's own content view, placed in the page column
/// under the RustKit chrome. `None` when it cannot be built (the caller
/// falls back to the shown view).
pub(crate) fn build_tab_view(
    window: &tao::window::Window,
    chrome: &ChromeView,
    shield: &ContentShield,
) -> Option<Arc<UnifiedContentWebView>> {
    let rect = last_content_rect()?;
    let at = rect.position.to_logical::<f64>(1.0);
    let size = rect.size.to_logical::<f64>(1.0);
    let bounds = rustkit_viewhost::Bounds::new(at.x as i32, at.y as i32, size.width as u32, size.height as u32);
    match RustKitView::content(window, bounds, shield.clone()) {
        Ok(view) => {
            // X11 puts a new window on top of its siblings.
            chrome.keep_on_top();
            Some(Arc::new(UnifiedContentWebView::RustKit(Arc::new(view))))
        }
        Err(e) => {
            warn!(error = %e, "Could not build a view for the tab; reusing the shown view");
            None
        }
    }
}

/// OPEN-URL: a link from another app as a new, active tab, the way `open_page_tab` opens a page's
/// `window.open`; only what `crate::external_urls::accepted` keeps (no `about:blank`). The tab made, if one was.
#[cfg(test)]
pub(crate) fn open_external_url(state: &Arc<Mutex<AppState>>, url: &str) -> Option<hiwave_core::types::TabId> {
    let url = crate::external_urls::accepted([url]).pop_front()?;
    open_page_tab(state, &url)
}
