//! Which window shows a frame that KWin lists no window for.
//!
//! Chrome draws its sign-in and permission prompts as Wayland subsurfaces of the
//! browser window. KWin scripts list windows and popups but no subsurfaces, and
//! accessibility does not say which window such a frame belongs to. It also reports
//! the same states and bounds while the prompt is hidden behind another tab (#1110).
//! So the picture of a window decides: what a shown frame holds stands in it at the
//! reported bounds, with quiet space around it.

use crate::{AtspiNode, Frame, FrameFacts, KWinScreenShot2Proxy, WindowSnapshot};
use atspi::proxy::accessible::ObjectRefExt;
use std::time::Duration;

pub(crate) type Bounds = (i32, i32, i32, i32);

/// So many pixels around an element have to be of one colour.
const RING: i64 = 2;
/// Pixels of one colour differ by at most this much in a channel.
const SAME_COLOUR: u8 = 12;
/// Text and symbols differ by more than this from what surrounds them.
const INK: u8 = 48;
/// A prompt has some dozens of nodes; a larger frame is judged by its first ones.
const SURVEY_NODES: usize = 400;
/// A search has 5 seconds by default, and the frames after this one need some too.
const PICTURE_TIMEOUT: Duration = Duration::from_secs(2);

/// A titled frame that KWin lists no window for.
pub(crate) struct DrawnFrame<'a> {
    pub(crate) bounds: Bounds,
    /// Name and bounds of each element that has none below it.
    pub(crate) leaves: Vec<(String, Bounds)>,
    /// The window whose picture shows the frame, with the bounds of that window's own
    /// frame, from which this frame's bounds are measured.
    pub(crate) host: Option<(&'a WindowSnapshot, Bounds)>,
}

impl<'a> DrawnFrame<'a> {
    /// Looks for the frame in the pictures of `hosts`, in their order.
    pub(crate) async fn look(
        bus: &zbus::Connection,
        frame: &atspi::ObjectRefOwned,
        bounds: Bounds,
        hosts: &[(&'a WindowSnapshot, Bounds)],
        screenshots: &KWinScreenShot2Proxy<'_>,
        errors: &mut Vec<String>,
    ) -> Self {
        let leaves = leaves(bus, frame).await;
        let mut host = None;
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
                && shows(&picture, &edges(&leaves, origin))
            {
                host = Some((window, origin));
                break;
            }
        }
        Self {
            bounds,
            leaves,
            host,
        }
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

/// The window that shows `element` of the frame with this `index`. The prompts of two
/// tabs can have one place and differ in their words alone, which a picture is not
/// read for: an element counts only when every frame seen at that place has it.
pub(crate) fn host_of<'a>(
    drawn: &[(usize, DrawnFrame<'a>)],
    index: usize,
    element: &AtspiNode,
) -> Option<(&'a WindowSnapshot, Bounds)> {
    let (_, own) = drawn.iter().find(|(other, _)| *other == index)?;
    let (window, origin) = own.host?;
    drawn
        .iter()
        .filter(|(other, frame)| {
            *other != index
                && frame.host.is_some_and(|(shown, _)| shown.id == window.id)
                && overlap(frame.bounds, own.bounds)
        })
        .all(|(_, frame)| {
            frame
                .leaves
                .iter()
                .any(|(name, bounds)| *name == element.name && *bounds == element.bounds)
        })
        .then_some((window, origin))
}

fn overlap(a: Bounds, b: Bounds) -> bool {
    let meet = |start: i32, length: i32, other: i32, other_length: i32| {
        i64::from(start) < i64::from(other) + i64::from(other_length)
            && i64::from(other) < i64::from(start) + i64::from(length)
    };
    meet(a.0, a.2, b.0, b.2) && meet(a.1, a.3, b.1, b.3)
}

async fn leaves(bus: &zbus::Connection, frame: &atspi::ObjectRefOwned) -> Vec<(String, Bounds)> {
    let mut leaves = Vec::new();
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
        {
            leaves.push((node.name, node.bounds));
        }
        stack.extend(children.into_iter().rev());
    }
    leaves
}

/// `[left, top, right, bottom]` of each leaf in the pixels of a window whose frame has
/// the bounds `origin`. Leaves with the same bounds are one.
fn edges(leaves: &[(String, Bounds)], origin: Bounds) -> Vec<[i64; 4]> {
    let mut edges: Vec<[i64; 4]> = leaves
        .iter()
        .map(|(_, (x, y, w, h))| {
            let left = i64::from(*x) - i64::from(origin.0);
            let top = i64::from(*y) - i64::from(origin.1);
            [left, top, left + i64::from(*w), top + i64::from(*h)]
        })
        .collect();
    edges.sort_unstable();
    edges.dedup();
    edges
}

/// Whether the picture shows a frame that has these elements. More than half of them
/// have to be seen, for a focus ring or a caret can hide one that is there, and at
/// least two: on a page full of small text one label of seven was seen by chance at
/// 45 of 2346 wrong places, and never two.
fn shows(picture: &Frame, elements: &[[i64; 4]]) -> bool {
    let seen = elements
        .iter()
        .filter(|element| stands_alone(picture, elements, **element))
        .count();
    seen >= 2 && seen * 2 > elements.len()
}

/// Whether the element has something drawn in its bounds and one colour around them.
/// What the others of `elements` cover of that ring is left out.
fn stands_alone(picture: &Frame, elements: &[[i64; 4]], element: [i64; 4]) -> bool {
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
                return false;
            };
            if difference(pixel, *ground.get_or_insert(pixel)) > SAME_COLOUR {
                return false;
            }
        }
    }
    let Some(ground) = ground else { return false };
    (top..bottom).any(|y| {
        (left..right)
            .any(|x| colour(picture, x, y).is_some_and(|pixel| difference(pixel, ground) > INK))
    })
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
    use super::shows;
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
            fill(picture, [x, top + 5, x + 2, bottom - 5], ink);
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
        assert!(shows(&prompt(WHITE, PANEL, WHITE), &PROMPT));
        // White on a white page.
        assert!(shows(&prompt(WHITE, WHITE, PANEL), &PROMPT));
        // The ring around the focused button crosses the quiet space of that one.
        let mut focused = prompt(WHITE, PANEL, WHITE);
        fill(&mut focused, [68, 133, 423, 134], WHITE);
        assert!(shows(&focused, &PROMPT));
    }

    #[test]
    fn issue1110_a_prompt_behind_another_tab_is_not_seen() {
        // Nothing where the words should be.
        assert!(!shows(&blank(PANEL), &PROMPT));
        // Lines of text that run through the places of the elements.
        let mut page = blank(WHITE);
        for top in (0..240).step_by(19) {
            write(&mut page, [2, top, 478, top + 19], PANEL);
        }
        assert!(!shows(&page, &PROMPT));
        // The prompt itself, at another place.
        let moved =
            PROMPT.map(|[left, top, right, bottom]| [left + 9, top + 11, right + 9, bottom + 11]);
        assert!(!shows(&prompt(WHITE, PANEL, WHITE), &moved));
        let outside =
            PROMPT.map(|[left, top, right, bottom]| [left - 900, top, right - 900, bottom]);
        assert!(!shows(&prompt(WHITE, PANEL, WHITE), &outside));
    }

    #[test]
    fn issue1110_one_element_alone_proves_nothing() {
        let picture = prompt(WHITE, PANEL, WHITE);
        assert!(!shows(&picture, &PROMPT[2..3]));
        assert!(shows(&picture, &PROMPT[2..4]));
        assert!(!shows(&picture, &[]));
    }
}
