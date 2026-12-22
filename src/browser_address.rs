//! What `browser_navigate` relies on instead of the window title: the address a
//! caller asked for as Chrome opens it, and, through AT-SPI, a Chromium window's
//! address bar, its selected tab and the address of the page it shows.

use atspi::proxy::accessible::ObjectRefExt;
use atspi::proxy::proxy_ext::ProxyExt;
use std::time::Duration;

/// Chrome does not navigate to a longer URL (`url::kMaxURLChars`). Chrome 156
/// opens 2097152 characters through CDP and aborts 2097153.
pub const URL_MAX_CHARS: usize = 2 * 1024 * 1024;
/// The address bar keeps this much of a paste: Chrome 156 kept 512000 of
/// 2097152 pasted characters and opened the shortened address.
pub const ADDRESS_BAR_MAX_CHARS: usize = 512_000;
/// A longer address is pasted into the address bar instead of typed key by key:
/// paced typing takes about 110 ms per character.
pub const TYPED_MAX_CHARS: usize = 128;
/// A longer address is shortened in a result or an error. Up to here it is whole,
/// so a caller can open it again.
const SHOWN_URL_CHARS: usize = 2000;

/// Chrome cuts the UTF-8 text of a Wayland window's title, the browser's own
/// segments included, to this many bytes (#1072).
const WINDOW_TITLE_BYTES: usize = 4000;

/// Chromium's Views class of the address bar; its accessible name is translated.
pub const ADDRESS_BAR_CLASS: &str = "OmniboxViewViews";
/// The address of the page Chrome shows when an address did not load.
const ERROR_PAGE_SCHEME: &str = "chrome-error:";
/// How long the browser may leave one question unanswered, whatever it is about. The
/// search for the address bar asks about 200 and has no limit of its own: a slow browser
/// answers each, in a session with 15 % of a processor within a second, and a limit on
/// the whole search gave it up while it was answering (#1109). When the browser ends, so
/// does the wait, as the bus then answers for it.
const UI_ANSWER_LIMIT: Duration = Duration::from_secs(10);
const UI_SURVEY_NODES: usize = 4000;
/// Controls of the browser's own interface that hold no address bar, tab strip
/// or page below them.
const UI_LEAF_ROLES: [atspi::Role; 13] = [
    atspi::Role::Button,
    atspi::Role::ToggleButton,
    atspi::Role::Static,
    atspi::Role::Label,
    atspi::Role::Notification,
    atspi::Role::Separator,
    atspi::Role::PageTab,
    atspi::Role::Image,
    atspi::Role::Link,
    atspi::Role::Menu,
    atspi::Role::MenuBar,
    atspi::Role::MenuItem,
    atspi::Role::Text,
];

/// The reason `url` cannot be opened, if any.
pub fn url_problem(url: &str) -> Option<String> {
    let characters = url.chars().count();
    if url.is_empty() {
        Some("the url is empty".to_owned())
    } else if url.chars().any(|ch| !ch.is_ascii_graphic()) {
        Some(
            "the url must be printable ASCII without spaces (percent-encode anything else)"
                .to_owned(),
        )
    } else if characters > URL_MAX_CHARS {
        Some(format!(
            "the url has {characters} characters and Chrome opens at most {URL_MAX_CHARS}"
        ))
    } else {
        None
    }
}

/// The length of `text` up to the first of `stops`.
fn length_before(text: &str, stops: &[char]) -> usize {
    text.split(stops).next().map_or(text.len(), str::len)
}

/// The scheme `url` starts with. `localhost:8080/x` names a host and a port,
/// as it does in the address bar.
fn scheme(url: &str) -> Option<&str> {
    let (scheme, rest) = url.split_once(':')?;
    let mut characters = scheme.chars();
    let named = characters.next().is_some_and(|ch| ch.is_ascii_alphabetic())
        && characters.all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '+' | '-'));
    let port = &rest[..length_before(rest, &['/', '?', '#'])];
    let is_port =
        !port.is_empty() && port.len() <= 5 && port.bytes().all(|byte| byte.is_ascii_digit());
    (named && !is_port).then_some(scheme)
}

/// `url` with the scheme the address is opened with. Without one the address bar
/// decides between an address and a search by the text's shape, so a bare host
/// gets `http://` (Chrome upgrades it to https where the site answers there) and
/// a leading `/` is a file path.
pub fn absolute_url(url: &str) -> String {
    if scheme(url).is_some() {
        url.to_owned()
    } else if url.starts_with("//") {
        format!("http:{url}")
    } else if url.starts_with('/') {
        format!("file://{url}")
    } else {
        format!("http://{url}")
    }
}

/// Whether the address bar opens `url` as an address whatever follows the scheme.
/// With any other scheme it may run a search for the text instead.
fn always_navigated(url: &str) -> bool {
    scheme(url).is_some_and(|scheme| {
        [
            "http",
            "https",
            "file",
            "about",
            "data",
            "blob",
            "view-source",
            "chrome",
            "chrome-extension",
            "devtools",
            "edge",
            "brave",
            "vivaldi",
        ]
        .iter()
        .any(|known| scheme.eq_ignore_ascii_case(known))
    })
}

/// The host of `url` with its port, and what follows it.
fn split_host(url: &str) -> (&str, &str) {
    let url = url.split_once("://").map_or(url, |(_, rest)| rest);
    url.split_at(length_before(url, &['/', '?', '#']))
}

/// Whether `text`, such as the title of a browser's prompt, names the site of the page
/// at `uri`: the host, or a domain that the host is part of, is a whole word in it.
/// Chrome 152 writes "shop.example" for a page of www.shop.example (#1110).
pub fn names_site(text: &str, uri: &str) -> bool {
    if !uri.contains("://") {
        return false;
    }
    let (host, _) = split_host(uri);
    let host = host[..length_before(host, &[':'])].to_lowercase();
    text.split(|ch: char| !(ch.is_alphanumeric() || matches!(ch, '.' | '-' | '_')))
        .map(|word| word.trim_matches('.').to_lowercase())
        .filter(|word| !word.is_empty())
        .any(|word| {
            // The last label alone, such as "example", is no site of a longer host.
            word == host
                || word.contains('.')
                    && host
                        .strip_suffix(word.as_str())
                        .is_some_and(|rest| rest.ends_with('.'))
        })
}

/// Whether the page at `landed` is the one that was asked for: same host, path,
/// query and fragment, ignoring the scheme, a leading `www.` and a trailing path
/// slash. Paths, queries and fragments stay case-sensitive.
pub fn same_destination(requested: &str, landed: &str) -> bool {
    let normalize = |url: &str| {
        let (host, rest) = split_host(url);
        let (path, suffix) = rest.split_at(length_before(rest, &['?', '#']));
        format!(
            "{}{}{}",
            host.to_ascii_lowercase().trim_start_matches("www."),
            path.trim_end_matches('/'),
            suffix
        )
    };
    normalize(requested) == normalize(landed)
}

/// Whether `landed` is a search for the text `entered` in the address bar: the
/// text is not an address the bar always opens, and the query of `landed`
/// carries it.
pub fn searched_for(entered: &str, landed: &str) -> bool {
    if always_navigated(entered) {
        return false;
    }
    let Some((_, query)) = landed.split_once('?') else {
        return false;
    };
    let mut decoded = Vec::with_capacity(query.len());
    let bytes = query.as_bytes();
    let mut index = 0;
    while let Some(&byte) = bytes.get(index) {
        let escaped = (byte == b'%')
            .then(|| query.get(index + 1..index + 3))
            .flatten()
            .and_then(|digits| u8::from_str_radix(digits, 16).ok());
        match escaped {
            Some(value) => {
                decoded.push(value);
                index += 3;
            }
            None => {
                decoded.push(if byte == b'+' { b' ' } else { byte });
                index += 1;
            }
        }
    }
    String::from_utf8_lossy(&decoded).contains(entered)
}

/// Whether `uri` is Chrome's page for an address that did not load.
pub fn is_error_page(uri: &str) -> bool {
    uri.starts_with(ERROR_PAGE_SCHEME)
}

/// `url` for a result: whole when short, else its start and its length.
pub fn shown_url(url: &str) -> String {
    let characters = url.chars().count();
    if characters <= SHOWN_URL_CHARS {
        return url.to_owned();
    }
    let head: String = url.chars().take(SHOWN_URL_CHARS).collect();
    format!("{head}…[{characters} characters]")
}

/// Whether a KWin caption is that of a window whose active tab has `title`:
/// the title alone, or followed by the browser's own segments. Both compare as
/// `caption_text`, so tabs whose titles differ in invisible characters alone
/// share a caption, as do tabs whose titles differ after `WINDOW_TITLE_BYTES`.
pub fn caption_names_tab(caption: &str, title: &str) -> bool {
    use crate::input_bridge::{caption_text, uncut_caption};
    if title.is_empty() {
        return false;
    }
    // The window's title as Chrome makes it: the lines of the tab's joined, and
    // the browser's segments behind it. It ends at a NUL. The title of a PDF can
    // hold both (#1068).
    let lines = title.replace('\n', "");
    let (title, window) = match lines.split_once('\0') {
        Some((title, _)) => (title, title.to_owned()),
        None => (lines.as_str(), format!("{lines} - ")),
    };
    let caption = caption_text(caption);
    let cut = &window[..window.floor_char_boundary(WINDOW_TITLE_BYTES)];
    caption == caption_text(title)
        || (window.len() > title.len()
            && caption
                .strip_prefix(&caption_text(&window))
                .is_some_and(|segments| segments.starts_with(' ')))
        || (window.len() >= WINDOW_TITLE_BYTES
            && uncut_caption(&caption) == uncut_caption(&caption_text(cut)))
}

/// What Chrome calls a tab without a title in the caption of its window, in each of
/// its languages, one to a line: the text of Chrome 152's language files that is
/// "Untitled" in English.
const UNTITLED_TAB: &str = include_str!("untitled_tab.txt");

/// Whether a KWin caption is that of a window whose active tab has no title, because
/// the page at `url` has not arrived: Chrome's word for such a tab stands in for the
/// title, and in an app window the host and path the app was started with.
pub fn caption_names_untitled_tab(caption: &str, url: &str) -> bool {
    UNTITLED_TAB
        .lines()
        .any(|untitled| caption_names_tab(caption, untitled))
        || app_name(url).is_some_and(|name| caption_names_tab(caption, &name))
}

/// The name Chrome gives an app window started with `--app=url`.
fn app_name(url: &str) -> Option<String> {
    let url = url::Url::parse(url).ok()?;
    Some(format!("{}_{}", url.host_str()?, url.path()))
}

/// The page a browser window shows.
#[derive(Clone, Debug)]
pub struct ShownPage {
    /// The address the document was loaded from. Empty for the blank page and
    /// for a document whose content has not arrived; a navigation inside the
    /// document (another fragment) does not change it.
    pub uri: String,
    pub loading: bool,
    /// The accessibility object of the document. A navigation replaces it, also
    /// when the address stays the same: a reload, or one error page after another.
    document: String,
}

impl ShownPage {
    /// Whether this is another document or another address than `earlier`.
    pub fn replaced(&self, earlier: &Self) -> bool {
        self.uri != earlier.uri || self.document != earlier.document
    }

    /// This page under the address `uri`, where the document does not report it.
    pub fn at(self, uri: &str) -> Self {
        Self {
            uri: uri.to_owned(),
            ..self
        }
    }
}

/// Whether `requested` is an address inside the document loaded from `shown`:
/// the same destination once both fragments are set aside.
pub fn same_document(requested: &str, shown: &str) -> bool {
    let without_fragment = |url: &str| url[..length_before(url, &['#'])].to_owned();
    !shown.is_empty() && same_destination(&without_fragment(requested), &without_fragment(shown))
}

#[derive(Debug)]
pub enum UiError {
    Bus(String),
    NoWindow,
    NoAddressBar,
    Ambiguous(usize),
    Unanswered,
}

impl std::fmt::Display for UiError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Bus(error) => write!(formatter, "the accessibility bus failed: {error}"),
            Self::NoWindow => write!(
                formatter,
                "accessibility lists no browser window with the active window's title"
            ),
            Self::NoAddressBar => write!(
                formatter,
                "the browser window exposes no {ADDRESS_BAR_CLASS} address bar through accessibility"
            ),
            Self::Ambiguous(count) => write!(
                formatter,
                "{count} browser windows of this process share the active window's title and none is marked active"
            ),
            Self::Unanswered => write!(
                formatter,
                "the browser left an accessibility question unanswered for {} s",
                UI_ANSWER_LIMIT.as_secs()
            ),
        }
    }
}

#[derive(Default)]
struct Survey {
    address_bar: Option<atspi::ObjectRefOwned>,
    tabs: Option<atspi::ObjectRefOwned>,
    page: Option<(ShownPage, Option<atspi::ObjectRefOwned>)>,
}

/// One browser window's address bar, tab strip and page, bound to accessibility
/// objects so that a later title change or another window's activation cannot
/// redirect the reads.
pub struct BrowserUi {
    bus: zbus::Connection,
    frame: atspi::ObjectRefOwned,
    address_bar: atspi::ObjectRefOwned,
    tabs: Option<atspi::ObjectRefOwned>,
    /// The parent of the page seen last, which a navigation keeps.
    page_parent: std::sync::Mutex<Option<atspi::ObjectRefOwned>>,
    /// Set once the browser has left a question unanswered.
    silent: std::sync::atomic::AtomicBool,
}

/// `question` with the one limit there is on waiting for the browser.
async fn in_time<T>(question: impl Future<Output = T>) -> Result<T, UiError> {
    tokio::time::timeout(UI_ANSWER_LIMIT, question)
        .await
        .map_err(|_| UiError::Unanswered)
}

/// The answer to one question about one element, None when the element has gone, as any
/// can at any time. The error is a browser that does not answer.
async fn answer<T, E>(question: impl Future<Output = Result<T, E>>) -> Result<Option<T>, UiError> {
    Ok(in_time(question).await?.ok())
}

async fn shown_page(
    node: &atspi::proxy::accessible::AccessibleProxy<'_>,
    states: atspi::StateSet,
) -> Result<Option<ShownPage>, UiError> {
    if !states.contains(atspi::State::Showing) {
        return Ok(None);
    }
    let Some(parts) = answer(node.proxies()).await? else {
        return Ok(None);
    };
    let Ok(document) = parts.document().await else {
        return Ok(None);
    };
    let uri = answer(document.get_attribute_value("URI")).await?;
    Ok(uri.map(|uri| ShownPage {
        uri,
        loading: states.contains(atspi::State::Busy),
        document: node.inner().path().to_string(),
    }))
}

/// Walk the showing part of `frame` for its address bar, tab strip and page.
/// Controls and the page's own content are not entered.
async fn survey(
    bus: &zbus::Connection,
    frame: &atspi::ObjectRefOwned,
    page_only: bool,
) -> Result<Survey, UiError> {
    let mut seen = Survey::default();
    let mut stack: Vec<(atspi::ObjectRefOwned, Option<atspi::ObjectRefOwned>)> =
        vec![(frame.clone(), None)];
    let mut visited = 0usize;
    while let Some((object, parent)) = stack.pop() {
        visited += 1;
        if visited > UI_SURVEY_NODES {
            break;
        }
        let Ok(node) = object.as_accessible_proxy(bus).await else {
            continue;
        };
        let Some(role) = answer(node.get_role()).await? else {
            continue;
        };
        let states = answer(node.get_state()).await?.unwrap_or_default();
        if role == atspi::Role::DocumentWeb {
            if seen.page.is_none()
                && let Some(page) = shown_page(&node, states).await?
            {
                seen.page = Some((page, parent));
                if page_only {
                    break;
                }
            }
        } else if role == atspi::Role::Entry {
            if seen.address_bar.is_none()
                && answer(node.get_attributes())
                    .await?
                    .is_some_and(|attributes| {
                        attributes.get("class").map(String::as_str) == Some(ADDRESS_BAR_CLASS)
                    })
            {
                seen.address_bar = Some(object);
            }
        } else if role == atspi::Role::PageTabList {
            if seen.tabs.is_none() {
                seen.tabs = Some(object);
            }
        } else if !UI_LEAF_ROLES.contains(&role) {
            // The frame itself is entered whatever it reports; below it a part
            // that is not showing holds nothing this window displays.
            if parent.is_some() && !states.contains(atspi::State::Showing) {
                continue;
            }
            for child in answer(node.get_children())
                .await?
                .unwrap_or_default()
                .into_iter()
                .rev()
            {
                stack.push((child, Some(object.clone())));
            }
        }
    }
    Ok(seen)
}

impl BrowserUi {
    /// Bind to the window of process `pid` whose caption is `caption`. `pid` is the
    /// window's client as KWin reports it; the accessibility bus sees the same
    /// process namespace.
    pub async fn locate(address: &str, caption: &str, pid: i32) -> Result<Self, UiError> {
        let bus_error = |error: zbus::Error| UiError::Bus(error.to_string());
        let bus = in_time(
            zbus::connection::Builder::address(address)
                .map_err(bus_error)?
                .auth_mechanism(zbus::AuthMechanism::Anonymous)
                .build(),
        )
        .await?
        .map_err(bus_error)?;
        let root = atspi::proxy::accessible::AccessibleProxy::builder(&bus)
            .destination("org.a11y.atspi.Registry")
            .map_err(bus_error)?
            .cache_properties(zbus::proxy::CacheProperties::No)
            .build()
            .await
            .map_err(bus_error)?;
        let daemon = in_time(zbus::fdo::DBusProxy::new(&bus))
            .await?
            .map_err(bus_error)?;
        let mut frames = Vec::new();
        for app in in_time(root.get_children()).await?.map_err(bus_error)? {
            let Some(owner) = app.name().cloned() else {
                continue;
            };
            let owner_pid =
                answer(daemon.get_connection_unix_process_id(zbus::names::BusName::Unique(owner)))
                    .await?;
            if owner_pid.is_some_and(|owner_pid| i64::from(owner_pid) != i64::from(pid)) {
                continue;
            }
            let Ok(app) = app.as_accessible_proxy(&bus).await else {
                continue;
            };
            for frame in answer(app.get_children()).await?.unwrap_or_default() {
                let Ok(node) = frame.as_accessible_proxy(&bus).await else {
                    continue;
                };
                if crate::input_bridge::caption_starts_with(
                    &answer(node.name()).await?.unwrap_or_default(),
                    caption,
                ) {
                    let active = answer(node.get_state())
                        .await?
                        .is_some_and(|states| states.contains(atspi::State::Active));
                    frames.push((frame, active));
                }
            }
        }
        if frames.len() > 1 && frames.iter().filter(|(_, active)| *active).count() == 1 {
            frames.retain(|(_, active)| *active);
        }
        let frame = match frames.len() {
            0 => return Err(UiError::NoWindow),
            1 => frames.swap_remove(0).0,
            count => return Err(UiError::Ambiguous(count)),
        };
        let seen = survey(&bus, &frame, false).await?;
        let address_bar = seen.address_bar.ok_or(UiError::NoAddressBar)?;
        Ok(Self {
            bus,
            frame,
            address_bar,
            tabs: seen.tabs,
            page_parent: std::sync::Mutex::new(seen.page.and_then(|(_, parent)| parent)),
            silent: std::sync::atomic::AtomicBool::new(false),
        })
    }

    /// What `read` finds. A browser that has left one question unanswered is not asked
    /// another: each would take the whole limit again.
    async fn ask<T>(&self, read: impl Future<Output = Result<Option<T>, UiError>>) -> Option<T> {
        use std::sync::atomic::Ordering::Relaxed;
        if self.silent.load(Relaxed) {
            return None;
        }
        read.await.unwrap_or_else(|_| {
            self.silent.store(true, Relaxed);
            None
        })
    }

    /// Whether the address bar holds the window's keyboard focus.
    pub async fn address_focused(&self) -> bool {
        self.ask(async {
            let Ok(node) = self.address_bar.as_accessible_proxy(&self.bus).await else {
                return Ok(None);
            };
            answer(node.get_state()).await
        })
        .await
        .is_some_and(|states| states.contains(atspi::State::Focused))
    }

    /// Ask the browser to focus its address bar. Unlike ctrl+l this does not
    /// pass through the page, which can delay or consume the shortcut.
    pub async fn focus_address(&self) -> bool {
        self.ask(async {
            let Ok(node) = self.address_bar.as_accessible_proxy(&self.bus).await else {
                return Ok(None);
            };
            let Some(parts) = answer(node.proxies()).await? else {
                return Ok(None);
            };
            let Ok(component) = parts.component().await else {
                return Ok(None);
            };
            answer(component.grab_focus()).await
        })
        .await
            == Some(true)
    }

    /// The whole text of the address bar.
    pub async fn address_text(&self) -> Option<String> {
        self.ask(async {
            let Ok(node) = self.address_bar.as_accessible_proxy(&self.bus).await else {
                return Ok(None);
            };
            let Some(parts) = answer(node.proxies()).await? else {
                return Ok(None);
            };
            let Ok(text) = parts.text().await else {
                return Ok(None);
            };
            let Some(characters) = answer(text.character_count()).await? else {
                return Ok(None);
            };
            answer(text.get_text(0, characters)).await
        })
        .await
    }

    /// The accessibility object of the selected tab, which a tab keeps while it
    /// navigates.
    pub async fn selected_tab(&self) -> Option<String> {
        let tabs = self.tabs.as_ref()?;
        self.ask(async {
            let Ok(list) = tabs.as_accessible_proxy(&self.bus).await else {
                return Ok(None);
            };
            for tab in answer(list.get_children()).await?.unwrap_or_default() {
                let Ok(node) = tab.as_accessible_proxy(&self.bus).await else {
                    continue;
                };
                if answer(node.get_state())
                    .await?
                    .is_some_and(|states| states.contains(atspi::State::Selected))
                {
                    return Ok(Some(tab.path_as_str().to_owned()));
                }
            }
            Ok(None)
        })
        .await
    }

    /// The page the window shows now.
    pub async fn page(&self) -> Option<ShownPage> {
        self.ask(async {
            let parent = self
                .page_parent
                .lock()
                .ok()
                .and_then(|parent| parent.clone());
            if let Some(parent) = parent
                && let Ok(node) = parent.as_accessible_proxy(&self.bus).await
            {
                for child in answer(node.get_children()).await?.unwrap_or_default() {
                    let Ok(child) = child.as_accessible_proxy(&self.bus).await else {
                        continue;
                    };
                    if answer(child.get_role()).await? != Some(atspi::Role::DocumentWeb) {
                        continue;
                    }
                    let states = answer(child.get_state()).await?.unwrap_or_default();
                    if let Some(page) = shown_page(&child, states).await? {
                        return Ok(Some(page));
                    }
                }
            }
            let Some((page, parent)) = survey(&self.bus, &self.frame, true).await?.page else {
                return Ok(None);
            };
            if let Ok(mut known) = self.page_parent.lock() {
                *known = parent;
            }
            Ok(Some(page))
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::{
        ADDRESS_BAR_MAX_CHARS, URL_MAX_CHARS, absolute_url, caption_names_tab, is_error_page,
        names_site, same_destination, same_document, searched_for, shown_url, url_problem,
    };

    #[test]
    fn issue1110_a_prompts_title_names_the_site_of_its_page() {
        let title = "Sign in to shop.example with id.example";
        for uri in [
            "https://shop.example/",
            "https://www.shop.example/cart?from=mail.example",
            "https://eu.www.Shop.example:8443/",
            "https://id.example/x",
        ] {
            assert!(names_site(title, uri), "{uri}");
        }
        for uri in [
            "https://mail.example/shop.example",
            "https://workshop.example/",
            "https://shop.example.org/",
            "https://example/",
            "file:///tmp/shop.example",
            "about:blank",
            "",
        ] {
            assert!(!names_site(title, uri), "{uri}");
        }
        assert!(names_site(
            "http://127.0.0.1:8411 wants to: Know your location",
            "http://127.0.0.1:8411/where"
        ));
        // The provider's own host is a word of both titles of the desktop case.
        assert!(names_site(
            "Sign in to shop.localhost with localhost",
            "http://localhost:80/"
        ));
        assert!(names_site(
            "Sign in to localhost with localhost.",
            "http://localhost/"
        ));
        assert!(!names_site(
            "Sign in to shop.example with id.example",
            "http://a.shop.test/"
        ));
    }

    #[test]
    fn urls_are_checked_for_what_chrome_can_open() {
        assert!(url_problem("learn.zybooks.com/zybook/X/chapter/3/section/14").is_none());
        assert!(url_problem("https://example.test/a?b=c#d").is_none());
        assert!(url_problem("").is_some());
        assert!(url_problem("two words").is_some());
        assert!(url_problem("caf\u{e9}.test").is_some());
        // #873: 2000 characters was this tool's limit, not Chrome's.
        assert!(url_problem(&format!("data:text/html,{}", "a".repeat(2001))).is_none());
        assert!(url_problem(&"a".repeat(URL_MAX_CHARS)).is_none());
        assert!(url_problem(&"a".repeat(URL_MAX_CHARS + 1)).is_some());
        const { assert!(ADDRESS_BAR_MAX_CHARS < URL_MAX_CHARS) };
    }

    #[test]
    fn an_address_without_a_scheme_is_never_left_to_the_search_heuristic() {
        // #865: a router address must not reach the address bar in a form it may search for.
        assert_eq!(absolute_url("192.168.1.1/path"), "http://192.168.1.1/path");
        assert_eq!(absolute_url("router.local"), "http://router.local");
        assert_eq!(absolute_url("router"), "http://router");
        assert_eq!(
            absolute_url("localhost:8090/v1/blocks"),
            "http://localhost:8090/v1/blocks"
        );
        assert_eq!(
            absolute_url("192.168.1.211:8090"),
            "http://192.168.1.211:8090"
        );
        assert_eq!(absolute_url("//cdn.test/x"), "http://cdn.test/x");
        assert_eq!(absolute_url("/tmp/page.html"), "file:///tmp/page.html");
        for kept in [
            "http://192.168.1.211:8090/v1/blocks",
            "HTTPS://Example.test",
            "file:///tmp/a.html",
            "about:blank",
            "chrome://extensions",
            "data:text/html,<p>x",
            "view-source:http://example.test/",
            "mailto:someone@example.test",
        ] {
            assert_eq!(absolute_url(kept), kept);
        }
    }

    #[test]
    fn a_landing_is_the_destination_only_with_its_path_query_and_fragment() {
        assert!(same_destination(
            "http://learn.zybooks.com/zybook/X/chapter/3/section/14",
            "https://learn.zybooks.com/zybook/X/chapter/3/section/14"
        ));
        assert!(!same_destination(
            "http://learn.zybooks.com/zybook/X/chapter/3/section/1",
            "https://learn.zybooks.com/zybook/X/chapter/3/section/14"
        ));
        assert!(same_destination(
            "http://example.test/a?x=1#top",
            "https://www.example.test/a/?x=1#top"
        ));
        assert!(!same_destination(
            "http://example.test/a?x=New",
            "https://example.test/a?x=old"
        ));
        assert!(!same_destination(
            "http://example.test/Part",
            "https://example.test/part"
        ));
        assert!(!same_destination(
            "http://example.test/a#new",
            "https://example.test/a#old"
        ));
        assert!(same_destination(
            "HTTPS://Example.test",
            "https://example.test/"
        ));
        assert!(!same_destination(
            "https://www.digikey.com/en/products/result?keywords=TwinMax",
            "https://www.digikey.com/en/products/filter/coaxial-cables-rf/475?s=N4Ig"
        ));
        // Another fragment is the same document, which keeps reporting the
        // address it was loaded from; another query or path is not.
        assert!(same_document(
            "http://example.test/a#two",
            "http://example.test/a#one"
        ));
        assert!(same_document(
            "http://example.test/a#two",
            "https://example.test/a"
        ));
        assert!(!same_document(
            "http://example.test/a?x=2#two",
            "http://example.test/a?x=1#two"
        ));
        assert!(!same_document(
            "http://example.test/b#one",
            "http://example.test/a#one"
        ));
        assert!(!same_document("about:blank", ""));
    }

    #[test]
    fn a_search_for_the_entered_text_is_told_from_a_redirect() {
        // #865: the address bar searched for the text it was left with.
        assert!(searched_for(
            "p://192.168.1.211:8090/v1/blocks",
            "https://www.google.com/search?q=p%3A%2F%2F192.168.1.211%3A8090%2Fv1%2Fblocks&oq=p&sourceid=chrome"
        ));
        assert!(searched_for(
            "web+thing:a/b",
            "https://duckduckgo.com/?q=web%2Bthing%3Aa%2Fb"
        ));
        // A sign-in redirect carries the address too, and is not a search.
        assert!(!searched_for(
            "https://mail.example.test/inbox",
            "https://accounts.example.test/login?continue=https%3A%2F%2Fmail.example.test%2Finbox"
        ));
        assert!(!searched_for("p://host/x", "https://host.test/other"));
    }

    #[test]
    fn results_name_error_pages_tabs_and_long_urls() {
        assert!(is_error_page("chrome-error://chromewebdata/"));
        assert!(!is_error_page("https://example.test/chrome-error:"));
        assert_eq!(shown_url("https://example.test/"), "https://example.test/");
        let long = format!("data:text/html,{}", "x".repeat(5000));
        let shown = shown_url(&long);
        assert!(shown.starts_with("data:text/html,xxx") && shown.ends_with("[5015 characters]"));
        assert!(shown.chars().count() < 2040);
        assert!(caption_names_tab("New Tab - Google Chrome", "New Tab"));
        assert!(caption_names_tab(
            "page - Audio playing - Google Chrome",
            "page"
        ));
        assert!(caption_names_tab("page", "page"));
        // #866: a tab is not the window's tab because its title starts the caption.
        assert!(!caption_names_tab("page-alpha - Google Chrome", "page"));
        assert!(!caption_names_tab("New Tab - Google Chrome", ""));
    }

    #[test]
    fn a_caption_names_its_tab_whatever_invisible_characters_the_title_has() {
        // #1068: the caption lost the U+FEFF at the start and kept the one at the end.
        assert!(caption_names_tab(
            "Alpha report\u{feff} - Google Chrome",
            "\u{feff}Alpha report\u{feff}"
        ));
        for invisible in [
            '\u{ad}',
            '\u{200b}',
            '\u{200e}',
            '\u{2060}',
            '\u{feff}',
            '\u{e0001}',
        ] {
            let title = format!("Alpha report{invisible}");
            // A Wayland window's caption keeps the character, an X11 window's does not.
            assert!(caption_names_tab(
                &format!("{title} - Google Chrome"),
                &title
            ));
            assert!(caption_names_tab("Alpha report - Google Chrome", &title));
            assert!(!caption_names_tab("Alpha report 2 - Google Chrome", &title));
            // KWin trims the space in front when nothing else is left of a title.
            assert!(caption_names_tab("- Google Chrome", &invisible.to_string()));
            assert!(!caption_names_tab(
                "Alpha - Google Chrome",
                &invisible.to_string()
            ));
        }
        assert!(caption_names_tab(
            "Alphareport - Google Chrome",
            "Alpha\nreport"
        ));
        assert!(caption_names_tab("Alpha", "Alpha\0report"));
        assert!(!caption_names_tab(
            "Alpha report - Google Chrome",
            "\0Alpha"
        ));
    }

    #[test]
    fn a_caption_names_a_tab_whose_page_has_not_arrived() {
        let slow = "http://127.0.0.1:8080/slow?page";
        // The captions KWin reports for Chrome 152 while that page loads.
        for caption in [
            "Untitled - Google Chrome",
            "Unbenannt - Google Chrome",
            "\u{7121}\u{984c} - Google Chrome",
            // Chrome marks the direction of a language written from right to left.
            "\u{200f}\u{202b}\u{200f}\u{5dc}\u{5dc}\u{5d0} \u{5e9}\u{5dd} - Google Chrome\u{202c}\u{200f}",
            // An app window.
            "127.0.0.1_/slow",
        ] {
            assert!(caption_names_untitled_tab(caption, slow), "{caption}");
        }
        for caption in [
            "Task Manager - Google Chrome",
            "Open File",
            "Google Chrome",
            "Untitled report - Google Chrome",
            "127.0.0.1_/other",
            "",
        ] {
            assert!(!caption_names_untitled_tab(caption, slow), "{caption}");
        }
        // Chrome does not say what a window opened by a script waits for.
        assert!(caption_names_untitled_tab("Untitled - Google Chrome", ""));
    }

    #[test]
    fn a_caption_names_its_tab_whatever_the_length_of_the_title() {
        // #1072: Chrome sends the first 4000 bytes of "TITLE - Google Chrome".
        for length in 3970..=4010 {
            let title = "x".repeat(length);
            let window = format!("{title} - Google Chrome");
            let caption = window[..window.len().min(4000)].trim_end();
            assert!(caption_names_tab(caption, &title), "{length}");
            // An app window has the title alone, an X11 window all of it.
            assert!(caption_names_tab(&title[..length.min(4000)], &title));
            assert!(caption_names_tab(&window, &title));
            assert!(
                !caption_names_tab(caption, &format!("y{title}")),
                "{length}"
            );
        }
        // The cut counts bytes: here it is inside the 1334th character.
        let title = "\u{6f22}".repeat(1500);
        for cut in ["", "\u{fffd}", "\u{fffd}\u{fffd}"] {
            let caption = format!("{}{cut}", "\u{6f22}".repeat(1333));
            assert!(caption_names_tab(&caption, &title));
        }
        assert!(!caption_names_tab(&"\u{6f22}".repeat(1332), &title));
        // The caption lacks characters that count for the cut.
        assert!(caption_names_tab(
            &"x".repeat(3997),
            &format!("\u{feff}{}", "x".repeat(5000))
        ));
        assert!(!caption_names_tab("page -", "page"));
    }
}
