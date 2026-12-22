//! Which window shows a frame that KWin lists no window for, and whether one does.
//!
//! Chrome draws its sign-in and permission prompts as Wayland subsurfaces of the
//! browser window. KWin scripts list windows and popups but no subsurfaces, and
//! accessibility does not say which window such a frame belongs to. It also reports
//! the same states and bounds while the prompt is hidden behind another tab (#1110).
//! So the picture of a window decides: what a shown frame holds stands in it at the
//! reported bounds, with quiet space around it.
//!
//! Chrome's bubbles, the popups of its extensions and the list below its address bar
//! are subsurfaces too, in frames without a title. Such a frame closes with its tab, but
//! one of the address bar's is loaded before it is first shown and is reported in the
//! meantime like an open one, over the buttons that are really there (#1122).

use crate::browser_address::{BrowserUi, names_site};
use crate::{Frame, FrameFacts, KWinScreenShot2Proxy, WindowSnapshot};
use atspi::proxy::accessible::ObjectRefExt;
use std::time::Duration;

pub(crate) type Bounds = (i32, i32, i32, i32);

/// So many pixels around an element have to be quiet.
const RING: i64 = 2;
/// A quiet pixel differs from the one beside it by at most this much in a channel, so a
/// colour gradient is quiet and the edge of a letter, a button or a page is not.
const SAME_COLOUR: u8 = 12;
/// Text and symbols differ by more than this from what surrounds them.
const INK: u8 = 48;
/// Words end this close to both sides of bounds that are made for them. In Chrome 152's
/// prompts it was 5 pixels at most, and 61 and 98 for titles as wide as the prompt.
const SIDE: i64 = 6;
/// A prompt has some dozens of nodes; a larger frame is judged by its first ones.
const SURVEY_NODES: usize = 400;
/// A search has 5 seconds by default, and the frames after this one need some too.
const PICTURE_TIMEOUT: Duration = Duration::from_secs(2);

/// An element of a drawn frame that holds no other one.
pub(crate) struct Leaf {
    pub(crate) name: String,
    pub(crate) bounds: Bounds,
    pub(crate) look: Look,
}

/// How the picture of a window shows an element at its place.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Look {
    /// Not at all.
    Absent,
    /// There is something with quiet space around it.
    Drawn,
    /// It also reaches from the left to the right side, so no shorter words are there.
    Filled,
}

/// A titled frame that KWin lists no window for.
pub(crate) struct DrawnFrame<'a> {
    pub(crate) title: String,
    pub(crate) bounds: Bounds,
    pub(crate) leaves: Vec<Leaf>,
    /// The window whose picture shows the frame, with the bounds of that window's own
    /// frame, from which this frame's bounds are measured.
    pub(crate) host: Option<(&'a WindowSnapshot, Bounds)>,
}

/// Where a drawn frame is shown.
pub(crate) enum Place<'a> {
    /// In this window, whose own frame has these bounds.
    Shown(&'a WindowSnapshot, Bounds),
    /// In no window of its application.
    Unseen,
    /// A window shows this frame or one with these titles, and neither its picture nor
    /// its page tells which.
    Rivals(Vec<String>),
}

impl<'a> DrawnFrame<'a> {
    /// Looks for the frame in the pictures of `hosts`, in their order.
    pub(crate) async fn look(
        bus: &zbus::Connection,
        frame: &atspi::ObjectRefOwned,
        facts: &FrameFacts<'_>,
        hosts: &[(&'a WindowSnapshot, Bounds)],
        screenshots: &KWinScreenShot2Proxy<'_>,
        errors: &mut Vec<String>,
    ) -> Self {
        let mut drawn = Self {
            title: facts.name.to_owned(),
            bounds: facts.bounds,
            leaves: leaves(bus, frame).await,
            host: None,
        };
        for &(window, origin) in hosts {
            let picture = match picture_of(window, screenshots).await {
                Ok(picture) => picture,
                Err(missing) => {
                    errors.push(missing.reason);
                    if missing.unanswered {
                        break;
                    }
                    continue;
                }
            };
            if let Some(looks) = shows(&picture, &edges(&drawn.leaves, origin)) {
                for (leaf, look) in drawn.leaves.iter_mut().zip(looks) {
                    leaf.look = look;
                }
                drawn.host = Some((window, origin));
                break;
            }
        }
        drawn
    }

    /// Whether both hold the same words at the same places, as the prompts of two tabs
    /// of one site do.
    fn says_the_same_as(&self, other: &DrawnFrame) -> bool {
        self.title == other.title
            && self.leaves.len() == other.leaves.len()
            && self
                .leaves
                .iter()
                .zip(&other.leaves)
                .all(|(own, other)| own.name == other.name && own.bounds == other.bounds)
    }

    /// Whether the picture shows this frame and not `other`: the elements that only this
    /// one has at their places fill them, and those that only the other one has do not.
    /// Words of different length can have the same bounds, as the titles of Chrome's
    /// sign-in prompts do, so two frames can differ in nothing a picture tells.
    fn rules_out(&self, other: &DrawnFrame) -> bool {
        let only = |frame: &DrawnFrame, rival: &DrawnFrame| -> Vec<bool> {
            frame
                .leaves
                .iter()
                .filter(|leaf| rival.leaves.iter().all(|other| other.bounds != leaf.bounds))
                .map(|leaf| leaf.look == Look::Filled)
                .collect()
        };
        let (own, others) = (only(self, other), only(other, self));
        !(own.is_empty() && others.is_empty())
            && (own.is_empty() || mostly(&own))
            && !mostly(&others)
    }
}

/// Whether the picture of `window` shows `popup`, an untitled frame with these bounds,
/// or why there is no picture to tell.
/// `own` is the frame of the window itself and its bounds, from which those of the popup
/// are measured. An element counts when it is there and what the window has below it is
/// not: "Dismiss" of the hidden popup lies around the star of "Bookmark this tab".
pub(crate) async fn shows_popup(
    bus: &zbus::Connection,
    popup: &atspi::ObjectRefOwned,
    bounds: Bounds,
    window: &WindowSnapshot,
    own: (&atspi::ObjectRefOwned, Bounds),
    screenshots: &KWinScreenShot2Proxy<'_>,
) -> Result<bool, String> {
    let mut leaves = leaves(bus, popup).await;
    // What is scrolled away has its place outside the popup.
    leaves.retain(|leaf| inside(leaf.bounds, bounds));
    let picture = picture_of(window, screenshots)
        .await
        .map_err(|missing| missing.reason)?;
    let elements = edges(&leaves, own.1);
    let mut seen = Vec::with_capacity(leaves.len());
    for (leaf, element) in leaves.iter().zip(&elements) {
        seen.push(
            is_there(&picture, &elements, *element)
                && !beneath(bus, own.0, leaf.bounds).await.is_some_and(|below| {
                    // A larger element, such as the page, reaches out of the popup.
                    inside(below, bounds)
                        && look_at(&picture, &[], edge(below, own.1)) != Look::Absent
                }),
        );
    }
    Ok(mostly(&seen))
}

/// The bounds of what a window's own frame has at the center of these bounds. A browser
/// does not name its popups there.
async fn beneath(
    bus: &zbus::Connection,
    own: &atspi::ObjectRefOwned,
    (x, y, w, h): Bounds,
) -> Option<Bounds> {
    use atspi::proxy::proxy_ext::ProxyExt;
    let hit = {
        let frame = own.as_accessible_proxy(bus).await.ok()?;
        frame
            .proxies()
            .await
            .ok()?
            .component()
            .await
            .ok()?
            .get_accessible_at_point(x + w / 2, y + h / 2, atspi::CoordType::Screen)
            .await
            .ok()?
    };
    let below = hit.as_accessible_proxy(bus).await.ok()?;
    Some(crate::atspi_node(&below).await.ok()?.bounds)
}

/// Why there is no picture of a window.
struct NoPicture {
    reason: String,
    /// KWin did not answer in time, so it is not asked for the next one either.
    unanswered: bool,
}

/// The picture of the window as KWin draws it: with its subsurfaces, also when others
/// cover it, and without the popups that are windows of their own.
async fn picture_of(
    window: &WindowSnapshot,
    screenshots: &KWinScreenShot2Proxy<'_>,
) -> Result<Frame, NoPicture> {
    let missing = |unanswered: bool, why: &str| NoPicture {
        reason: format!("picture of window {}: {why}", window.id),
        unanswered,
    };
    let capture = tokio::time::timeout(
        crate::scaled_for_pressure(PICTURE_TIMEOUT),
        crate::capture_source_inner(screenshots, Some(&window.id), false),
    );
    let picture = match capture.await {
        Ok(Ok(picture)) => picture,
        Ok(Err(error)) => return Err(missing(false, &error.message)),
        Err(_) => return Err(missing(true, "KWin did not answer")),
    };
    let size = |pixels: u32| i32::try_from(pixels).unwrap_or(i32::MAX);
    let whole = (0, 0, size(picture.0), size(picture.1));
    if crate::find_ui_frame_aligned(window, whole) {
        Ok(picture)
    } else {
        Err(missing(false, "it has another size than the window"))
    }
}

/// The shown windows of application `app` that a frame of it can be drawn into, the
/// active one first, each with the bounds of its own frame. Which of two frames with
/// one caption belongs to which window does not matter while both have the same bounds.
pub(crate) fn hosts<'a>(
    windows: &'a [WindowSnapshot],
    frames: &[FrameFacts],
    paired: &[Option<(&'a WindowSnapshot, &'static str)>],
    app: usize,
) -> Vec<(&'a WindowSnapshot, Bounds)> {
    let mut hosts: Vec<(&WindowSnapshot, Bounds)> = windows
        .iter()
        .filter(|window| !window.minimized && !window.hidden && !window.popup)
        .filter_map(|window| {
            let mut own = frames
                .iter()
                .zip(paired)
                .filter(|(frame, pair)| {
                    frame.app == app
                        && crate::find_ui_frame_aligned(window, frame.bounds)
                        && match pair {
                            Some((other, _)) => other.id == window.id,
                            None => {
                                frame.may_own(window)
                                    && !crate::find_ui_captioned_windows(
                                        std::slice::from_ref(window),
                                        frame.name,
                                    )
                                    .is_empty()
                            }
                        }
                })
                .map(|(frame, _)| frame.bounds);
            let first = own.next()?;
            own.all(|other| other == first).then_some((window, first))
        })
        .collect();
    hosts.sort_by_key(|(window, _)| (!window.active, std::cmp::Reverse(window.stacking_order)));
    hosts
}

/// The place of every drawn frame, each with the frame's index. Where the picture leaves
/// more than one prompt, the page that their window shows is asked for its address, over
/// the accessibility bus at `bus_address`.
pub(crate) async fn places<'a>(
    drawn: &[(usize, DrawnFrame<'a>)],
    bus_address: &str,
    errors: &mut Vec<String>,
) -> Vec<(usize, Place<'a>)> {
    let mut pages: Vec<(&str, Option<String>)> = Vec::new();
    let mut places = Vec::new();
    for (index, frame) in drawn {
        let Some(mut place) = place_of(drawn, *index, None) else {
            continue;
        };
        if matches!(place, Place::Rivals(_))
            && let Some((window, _)) = frame.host
        {
            if pages.iter().all(|(id, _)| *id != window.id) {
                let page = match BrowserUi::locate(bus_address, &window.title, window.pid).await {
                    Ok(browser) => browser.page().await.map(|page| page.uri),
                    Err(error) => {
                        errors.push(format!("page of window {}: {error}", window.id));
                        None
                    }
                };
                pages.push((window.id.as_str(), page));
            }
            let page = pages.iter().find(|(id, _)| *id == window.id);
            if let Some((_, Some(uri))) = page
                && let Some(settled) = place_of(drawn, *index, Some(uri.as_str()))
            {
                place = settled;
            }
        }
        places.push((*index, place));
    }
    places
}

/// Where the frame with this `index` is shown, or None when it is no drawn one. The
/// prompts of two tabs can have one place, and the hidden one keeps its bounds. The
/// picture decides between them, and where it does not, `page` does, the address of the
/// page in front: the prompt that is shown is the one whose title names its site.
pub(crate) fn place_of<'a>(
    drawn: &[(usize, DrawnFrame<'a>)],
    index: usize,
    page: Option<&str>,
) -> Option<Place<'a>> {
    let (_, own) = drawn.iter().find(|(other, _)| *other == index)?;
    let Some((window, origin)) = own.host else {
        return Some(Place::Unseen);
    };
    let mut rivals = Vec::new();
    for (other, frame) in drawn {
        if *other == index
            || !frame.host.is_some_and(|(host, _)| host.id == window.id)
            || !overlap(frame.bounds, own.bounds)
            || frame.says_the_same_as(own)
        {
            continue;
        }
        if frame.rules_out(own) {
            return Some(Place::Unseen);
        }
        if !own.rules_out(frame) {
            rivals.push(frame.title.clone());
        }
    }
    if rivals.is_empty() {
        return Some(Place::Shown(window, origin));
    }
    if let Some(page) = page {
        let named: Vec<&String> = rivals
            .iter()
            .filter(|title| names_site(title, page))
            .collect();
        match (names_site(&own.title, page), named.as_slice()) {
            (true, []) => return Some(Place::Shown(window, origin)),
            // Two tabs of the site in front have one title.
            (false, [title, others @ ..]) if others.iter().all(|other| other == title) => {
                return Some(Place::Unseen);
            }
            _ => {}
        }
    }
    Some(Place::Rivals(rivals))
}

fn overlap(a: Bounds, b: Bounds) -> bool {
    let meet = |start: i32, length: i32, other: i32, other_length: i32| {
        i64::from(start) < i64::from(other) + i64::from(other_length)
            && i64::from(other) < i64::from(start) + i64::from(length)
    };
    meet(a.0, a.2, b.0, b.2) && meet(a.1, a.3, b.1, b.3)
}

/// Whether the whole of `part` lies in `whole`.
fn inside(part: Bounds, whole: Bounds) -> bool {
    let within = |start: i32, length: i32, other: i32, other_length: i32| {
        other <= start
            && i64::from(start) + i64::from(length) <= i64::from(other) + i64::from(other_length)
    };
    within(part.0, part.2, whole.0, whole.2) && within(part.1, part.3, whole.1, whole.3)
}

/// The elements below `frame` that hold no other one, one for each place. A web page's
/// button holds nodes that are none. What accessibility itself calls hidden, such as the
/// options of a closed list, is left out.
async fn leaves(bus: &zbus::Connection, frame: &atspi::ObjectRefOwned) -> Vec<Leaf> {
    let mut found: Vec<(Leaf, bool)> = Vec::new();
    let mut stack = vec![(frame.clone(), None::<usize>)];
    for _ in 0..SURVEY_NODES {
        let Some((object, mut holder)) = stack.pop() else {
            break;
        };
        let Ok(accessible) = object.as_accessible_proxy(bus).await else {
            continue;
        };
        if let Ok(node) = crate::atspi_node(&accessible).await
            && node.is_useful()
            && node.states.iter().any(|state| state == "visible")
        {
            if let Some((_, holds)) = holder.and_then(|holder| found.get_mut(holder)) {
                *holds = true;
            }
            holder = Some(found.len());
            let leaf = Leaf {
                name: node.name,
                bounds: node.bounds,
                look: Look::Absent,
            };
            found.push((leaf, false));
        }
        let children = accessible.get_children().await.unwrap_or_default();
        stack.extend(children.into_iter().rev().map(|child| (child, holder)));
    }
    let mut leaves: Vec<Leaf> = Vec::new();
    for (leaf, holds) in found {
        if !holds && leaves.iter().all(|other| other.bounds != leaf.bounds) {
            leaves.push(leaf);
        }
    }
    leaves
}

fn edges(leaves: &[Leaf], origin: Bounds) -> Vec<[i64; 4]> {
    leaves
        .iter()
        .map(|leaf| edge(leaf.bounds, origin))
        .collect()
}

/// `[left, top, right, bottom]` of these bounds in the pixels of a window whose frame has
/// the bounds `origin`.
fn edge((x, y, w, h): Bounds, origin: Bounds) -> [i64; 4] {
    let left = i64::from(x) - i64::from(origin.0);
    let top = i64::from(y) - i64::from(origin.1);
    [left, top, left + i64::from(w), top + i64::from(h)]
}

/// How the picture shows each of the elements, or None when it does not show a frame
/// that has them. At least two have to be there: on a page full of small text one label
/// of seven was seen by chance at 45 of 2346 wrong places, and never two.
fn shows(picture: &Frame, elements: &[[i64; 4]]) -> Option<Vec<Look>> {
    let looks: Vec<Look> = elements
        .iter()
        .map(|element| look_at(picture, elements, *element))
        .collect();
    let there: Vec<bool> = looks.iter().map(|look| *look != Look::Absent).collect();
    (mostly(&there) && there.iter().filter(|there| **there).count() >= 2).then_some(looks)
}

/// More than half: a focus ring or a caret can hide an element that is there.
fn mostly(seen: &[bool]) -> bool {
    seen.iter().filter(|seen| **seen).count() * 2 > seen.len()
}

/// Whether the picture shows an element of a popup. A row of a list reaches to the edges
/// of its popup, and a button fills a small one: those have quiet space within their
/// bounds instead of around them. A marked row and the last one above a popup's round
/// corners have it as far from both ends as the row is high.
fn is_there(picture: &Frame, elements: &[[i64; 4]], element: [i64; 4]) -> bool {
    let [left, top, right, bottom] = element;
    let (width, height) = (right - left, bottom - top);
    let within = |end: i64| {
        let inner = [left + end, top + RING, right - end, bottom - RING];
        width > 2 * end && height > 2 * RING && look_at(picture, &[], inner) != Look::Absent
    };
    look_at(picture, elements, element) != Look::Absent
        || within(RING)
        || width > 4 * height && within(height)
}

/// An element is there when something is drawn in its bounds and quiet space is around
/// them. What the others of `elements` cover of that ring is left out.
fn look_at(picture: &Frame, elements: &[[i64; 4]], element: [i64; 4]) -> Look {
    let [left, top, right, bottom] = element;
    let within = |[left, top, right, bottom]: [i64; 4], margin: i64, x: i64, y: i64| {
        (left - margin..right + margin).contains(&x) && (top - margin..bottom + margin).contains(&y)
    };
    // A letter's smoothed edge can lie one pixel outside its bounds.
    let taken = |x: i64, y: i64| {
        elements
            .iter()
            .any(|other| *other != element && within(*other, RING + 1, x, y))
    };
    let mut ring = false;
    for away in 1..=RING {
        let (across, down) = (left - away..right + away, top - away..bottom + away);
        let sides: [Vec<(i64, i64)>; 4] = [
            across.clone().map(|x| (x, top - away)).collect(),
            across.map(|x| (x, bottom + away - 1)).collect(),
            down.clone().map(|y| (left - away, y)).collect(),
            down.map(|y| (right + away - 1, y)).collect(),
        ];
        for side in sides {
            let mut before: Option<[u8; 3]> = None;
            for (x, y) in side {
                if taken(x, y) {
                    before = None;
                    continue;
                }
                let Some(pixel) = colour(picture, x, y) else {
                    return Look::Absent;
                };
                if before.is_some_and(|before| difference(pixel, before) > SAME_COLOUR) {
                    return Look::Absent;
                }
                before = Some(pixel);
                ring = true;
            }
        }
    }
    if !ring {
        return Look::Absent;
    }
    // Ink differs from the ring on every side of it, which a gradient does not.
    let ink = |x: i64, y: i64| {
        colour(picture, x, y).is_some_and(|pixel| {
            [(left - 1, y), (right, y), (x, top - 1), (x, bottom)]
                .into_iter()
                .filter(|(x, y)| !taken(*x, *y))
                .filter_map(|(x, y)| colour(picture, x, y))
                .all(|ground| difference(pixel, ground) > INK)
        })
    };
    let mut inked = (left..right).filter(|x| (top..bottom).any(|y| ink(*x, y)));
    let Some(first) = inked.next() else {
        return Look::Absent;
    };
    let last = inked.next_back().unwrap_or(first);
    if first - left <= SIDE && right - 1 - last <= SIDE {
        Look::Filled
    } else {
        Look::Drawn
    }
}

fn colour(picture: &Frame, x: i64, y: i64) -> Option<[u8; 3]> {
    let pixel = crate::frame_pixel(picture, u32::try_from(x).ok()?, u32::try_from(y).ok()?).ok()?;
    pixel.first_chunk().copied()
}

fn difference(a: [u8; 3], b: [u8; 3]) -> u8 {
    a.iter()
        .zip(b)
        .map(|(a, b)| a.abs_diff(b))
        .max()
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::{Look, inside, is_there, look_at, shows};
    use crate::Frame;

    const WHITE: [u8; 3] = [255, 255, 255];
    const PANEL: [u8; 3] = [31, 32, 32];

    /// A sign-in prompt: title, close button, name, address, the button that signs in,
    /// and a line of text that a link continues without a gap.
    const PROMPT: [[i64; 4]; 7] = [
        [70, 22, 393, 45],
        [393, 20, 421, 48],
        [112, 73, 195, 96],
        [112, 96, 239, 119],
        [70, 135, 421, 175],
        [70, 188, 291, 211],
        [291, 188, 372, 211],
    ];

    fn blank(colour: [u8; 3]) -> Frame {
        let [r, g, b] = colour;
        (480, 260, 480 * 4, [r, g, b, 255].repeat(480 * 260))
    }

    fn fill(picture: &mut Frame, [left, top, right, bottom]: [i64; 4], colour: [u8; 3]) {
        let stride = i64::from(picture.2);
        for y in top..bottom.min(i64::from(picture.1)) {
            for x in left..right.min(i64::from(picture.0)) {
                let start = usize::try_from(y * stride + x * 4).unwrap_or_default();
                picture.3[start..start + 3].copy_from_slice(&colour);
            }
        }
    }

    /// Upright strokes from the left to the right edge, with room above and below.
    fn write(picture: &mut Frame, [left, top, right, bottom]: [i64; 4], ink: [u8; 3]) {
        for x in (left..right).step_by(4) {
            fill(picture, [x, top + 5, right.min(x + 2), bottom - 5], ink);
        }
    }

    fn prompt(page: [u8; 3], panel: [u8; 3], ink: [u8; 3]) -> Frame {
        let mut picture = blank(page);
        fill(&mut picture, [58, 8, 433, 240], panel);
        for element in PROMPT {
            write(&mut picture, element, ink);
        }
        picture
    }

    /// A picture whose colour changes by one step every second pixel, from left to right.
    fn gradient() -> Frame {
        let mut picture = blank(PANEL);
        for x in 0..480 {
            let shade = u8::try_from(x / 2).unwrap_or(u8::MAX);
            fill(&mut picture, [x, 0, x + 1, 260], [shade, 40, 120]);
        }
        picture
    }

    #[test]
    fn issue1122_a_button_on_a_gradient_is_there() {
        // An extension's popup can have any background.
        let button = [100, 60, 300, 100];
        let mut picture = gradient();
        assert!(!is_there(&picture, &[button], button), "nothing is drawn");
        write(&mut picture, [130, 65, 270, 95], WHITE);
        assert!(is_there(&picture, &[button], button));
    }

    /// The rows of a list reach to the edges of their popup, where the page begins.
    #[test]
    fn issue1122_the_rows_of_an_open_list_are_there() {
        let rows = [[60, 40, 420, 80], [60, 80, 420, 120], [60, 120, 420, 160]];
        let mut page = blank(WHITE);
        for top in (0..240).step_by(19) {
            write(&mut page, [2, top, 478, top + 19], PANEL);
        }
        for row in rows {
            assert!(!is_there(&page, &rows, row), "{row:?} without the list");
        }
        fill(&mut page, [60, 40, 420, 160], PANEL);
        for row in rows {
            let [left, top, ..] = row;
            write(&mut page, [left + 40, top + 8, left + 160, top + 32], WHITE);
            assert!(is_there(&page, &rows, row), "{row:?} in the open list");
        }
    }

    /// With one suggestion the address bar's list is a marked row above round corners.
    #[test]
    fn issue1122_a_marked_row_alone_is_there() {
        let row = [60, 40, 420, 80];
        let mut picture = blank(WHITE);
        fill(&mut picture, [60, 20, 420, 84], PANEL);
        for (cut, y) in [(1, 78), (2, 79), (3, 80), (5, 81), (8, 82), (12, 83)] {
            fill(&mut picture, [60, y, 60 + cut, y + 1], WHITE);
            fill(&mut picture, [420 - cut, y, 420, y + 1], WHITE);
        }
        assert!(!is_there(&picture, &[row], row), "nothing is written");
        // The mark: a bar at the left end, and a lighter ground with a round right end.
        fill(&mut picture, [64, 40, 396, 80], [60, 60, 60]);
        fill(&mut picture, [396, 50, 404, 70], [60, 60, 60]);
        fill(&mut picture, [60, 40, 64, 78], [168, 199, 250]);
        write(&mut picture, [116, 48, 230, 72], WHITE);
        assert!(is_there(&picture, &[row], row));
        // Text that runs through the row's place is not one.
        let mut page = blank(WHITE);
        for top in (0..240).step_by(19) {
            write(&mut page, [2, top, 478, top + 19], PANEL);
        }
        assert!(!is_there(&page, &[row], row));
    }

    /// "Dismiss" of the popup that is not open lies around the star of the address bar,
    /// and looks there where the bar has the colour of its surroundings.
    #[test]
    fn issue1122_the_star_below_a_closed_popup_is_told_from_its_button() {
        let (dismiss, star) = ([200, 51, 236, 87], [208, 51, 232, 75]);
        let mut closed = blank(PANEL);
        fill(&mut closed, [213, 56, 227, 70], WHITE);
        assert!(is_there(&closed, &[dismiss], dismiss));
        assert_ne!(look_at(&closed, &[], star), Look::Absent);
        // Open, its cross stands in the middle of the button and across the star's edge.
        let mut open = blank(PANEL);
        fill(&mut open, [210, 61, 226, 77], WHITE);
        assert!(is_there(&open, &[dismiss], dismiss));
        assert_eq!(look_at(&open, &[], star), Look::Absent);
    }

    #[test]
    fn issue1122_what_reaches_out_of_a_popup_is_not_inside() {
        let popup = (99, 25, 1064, 107);
        assert!(inside((1105, 51, 24, 24), popup));
        assert!(inside(popup, popup));
        assert!(!inside((0, 87, 1280, 633), popup), "the page");
        assert!(!inside((1105, 120, 24, 24), popup), "scrolled away");
    }

    #[test]
    fn issue1110_a_prompt_is_seen_where_it_is_shown() {
        assert!(shows(&prompt(WHITE, PANEL, WHITE), &PROMPT).is_some());
        // White on a white page.
        assert!(shows(&prompt(WHITE, WHITE, PANEL), &PROMPT).is_some());
        // The ring around the focused button crosses the quiet space of that one.
        let mut focused = prompt(WHITE, PANEL, WHITE);
        fill(&mut focused, [68, 133, 423, 134], WHITE);
        assert!(shows(&focused, &PROMPT).is_some());
    }

    #[test]
    fn issue1110_a_prompt_behind_another_tab_is_not_seen() {
        // Nothing where the words should be.
        assert!(shows(&blank(PANEL), &PROMPT).is_none());
        // Lines of text that run through the places of the elements.
        let mut page = blank(WHITE);
        for top in (0..240).step_by(19) {
            write(&mut page, [2, top, 478, top + 19], PANEL);
        }
        assert!(shows(&page, &PROMPT).is_none());
        // The prompt itself, at another place.
        let moved =
            PROMPT.map(|[left, top, right, bottom]| [left + 9, top + 11, right + 9, bottom + 11]);
        assert!(shows(&prompt(WHITE, PANEL, WHITE), &moved).is_none());
        let outside =
            PROMPT.map(|[left, top, right, bottom]| [left - 900, top, right - 900, bottom]);
        assert!(shows(&prompt(WHITE, PANEL, WHITE), &outside).is_none());
    }

    #[test]
    fn issue1110_one_element_alone_proves_nothing() {
        let picture = prompt(WHITE, PANEL, WHITE);
        assert!(shows(&picture, &PROMPT[2..3]).is_none());
        assert!(shows(&picture, &PROMPT[2..4]).is_some());
        assert!(shows(&picture, &[]).is_none());
    }

    /// #1110: two titles of different length, each in bounds made for it. Whichever is
    /// drawn, the picture tells it from the other one.
    #[test]
    fn issue1110_words_are_told_from_shorter_and_longer_ones() {
        let short = [70, 22, 295, 45];
        let long = [70, 22, 382, 45];
        let look = |drawn: [i64; 4], asked: [i64; 4]| {
            let mut elements = PROMPT;
            elements[0] = drawn;
            let mut picture = blank(PANEL);
            for element in elements {
                write(&mut picture, element, WHITE);
            }
            elements[0] = asked;
            shows(&picture, &elements).map(|looks| looks[0])
        };
        assert_eq!(look(short, short), Some(Look::Filled));
        assert_eq!(look(short, long), Some(Look::Drawn));
        assert_eq!(look(long, long), Some(Look::Filled));
        assert_eq!(look(long, short), Some(Look::Absent));
    }
}
