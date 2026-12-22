//! Which window shows a frame that KWin lists no window for.
//!
//! Chrome draws its sign-in and permission prompts as Wayland subsurfaces of the
//! browser window. KWin scripts list windows and popups but no subsurfaces, and
//! accessibility does not say which window such a frame belongs to. It also reports
//! the same states and bounds while the prompt is hidden behind another tab (#1110).
//! So the picture of a window decides: what a shown frame holds stands in it at the
//! reported bounds, with quiet space around it.

use crate::browser_address::{BrowserUi, names_site};
use crate::{Frame, FrameFacts, KWinScreenShot2Proxy, WindowSnapshot};
use atspi::proxy::accessible::ObjectRefExt;
use std::time::Duration;

pub(crate) type Bounds = (i32, i32, i32, i32);

/// So many pixels around an element have to be of one colour.
const RING: i64 = 2;
/// Pixels of one colour differ by at most this much in a channel.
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

/// An element of a drawn frame that has none below it.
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
            // KWin draws a window with its subsurfaces, also when others cover it.
            let capture = tokio::time::timeout(
                crate::scaled_for_pressure(PICTURE_TIMEOUT),
                crate::capture_source_inner(screenshots, Some(&window.id), false),
            );
            let picture = match capture.await {
                Ok(Ok(picture)) => picture,
                Ok(Err(error)) => {
                    errors.push(format!(
                        "picture of window {}: {}",
                        window.id, error.message
                    ));
                    continue;
                }
                Err(_) => {
                    errors.push(format!(
                        "picture of window {}: KWin did not answer",
                        window.id
                    ));
                    break;
                }
            };
            let size = |pixels: u32| i32::try_from(pixels).unwrap_or(i32::MAX);
            let whole = (0, 0, size(picture.0), size(picture.1));
            if crate::find_ui_frame_aligned(window, whole)
                && let Some(looks) = shows(&picture, &edges(&drawn.leaves, origin))
            {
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

/// The elements below `frame` that have none below them, one for each place.
async fn leaves(bus: &zbus::Connection, frame: &atspi::ObjectRefOwned) -> Vec<Leaf> {
    let mut leaves: Vec<Leaf> = Vec::new();
    let mut stack = vec![frame.clone()];
    for _ in 0..SURVEY_NODES {
        let Some(object) = stack.pop() else { break };
        let Ok(accessible) = object.as_accessible_proxy(bus).await else {
            continue;
        };
        let children = accessible.get_children().await.unwrap_or_default();
        if children.is_empty()
            && let Ok(node) = crate::atspi_node(&accessible).await
            && node.is_useful()
            && leaves.iter().all(|leaf| leaf.bounds != node.bounds)
        {
            leaves.push(Leaf {
                name: node.name,
                bounds: node.bounds,
                look: Look::Absent,
            });
        }
        stack.extend(children.into_iter().rev());
    }
    leaves
}

/// `[left, top, right, bottom]` of each leaf in the pixels of a window whose frame has
/// the bounds `origin`.
fn edges(leaves: &[Leaf], origin: Bounds) -> Vec<[i64; 4]> {
    leaves
        .iter()
        .map(|leaf| {
            let (x, y, w, h) = leaf.bounds;
            let left = i64::from(x) - i64::from(origin.0);
            let top = i64::from(y) - i64::from(origin.1);
            [left, top, left + i64::from(w), top + i64::from(h)]
        })
        .collect()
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

/// An element is there when something is drawn in its bounds and one colour is around
/// them. What the others of `elements` cover of that ring is left out.
fn look_at(picture: &Frame, elements: &[[i64; 4]], element: [i64; 4]) -> Look {
    let [left, top, right, bottom] = element;
    let within = |[left, top, right, bottom]: [i64; 4], margin: i64, x: i64, y: i64| {
        (left - margin..right + margin).contains(&x) && (top - margin..bottom + margin).contains(&y)
    };
    let mut ground: Option<[u8; 3]> = None;
    for y in top - RING..bottom + RING {
        for x in left - RING..right + RING {
            // A letter's smoothed edge can lie one pixel outside its bounds.
            if within(element, 0, x, y)
                || elements
                    .iter()
                    .any(|other| *other != element && within(*other, RING + 1, x, y))
            {
                continue;
            }
            let Some(pixel) = colour(picture, x, y) else {
                return Look::Absent;
            };
            if difference(pixel, *ground.get_or_insert(pixel)) > SAME_COLOUR {
                return Look::Absent;
            }
        }
    }
    let Some(ground) = ground else {
        return Look::Absent;
    };
    let mut inked = (left..right).filter(|x| {
        (top..bottom)
            .any(|y| colour(picture, *x, y).is_some_and(|pixel| difference(pixel, ground) > INK))
    });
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
    use super::{Look, shows};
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
