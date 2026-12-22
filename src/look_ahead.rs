//! A walk over an accessibility tree in document order that asks about several nodes at
//! once.
//!
//! Every question to an application is a call over the accessibility bus, and Chrome has
//! no call that gives more than one node. A search asked six questions for each node, one
//! after the other. On a page of 8,000 nodes that took 3 seconds on a fast machine and
//! more than the 5 seconds a search has on a slow one. Measured with Chrome 152 over
//! 3,000 nodes: 352 to 407 microseconds a node for the six in turn, and 110 to 115 for
//! name, role and children of eight nodes at once.

use atspi::proxy::accessible::ObjectRefExt;

/// Nodes asked about at once. Four gave 112 to 114 microseconds a node and sixteen 95 to
/// 104, and each open question is compared with every answer that comes in.
const AHEAD: usize = 8;

/// A node of the walk, which `Object` names.
pub(crate) struct Step<Object> {
    pub(crate) id: usize,
    /// The step whose child this node is.
    pub(crate) parent: Option<usize>,
    pub(crate) object: Object,
    /// Its name and role, or None when it did not answer.
    pub(crate) label: Option<(String, String)>,
    asked: bool,
}

/// The known nodes that are still to come, the next one last.
struct Coming<Object> {
    steps: Vec<Step<Object>>,
    ids: usize,
}

impl<Object> Coming<Object> {
    fn new(top: Object) -> Self {
        let mut coming = Self {
            steps: Vec::new(),
            ids: 0,
        };
        coming.insert(0, None, vec![top]);
        coming
    }

    /// The places of the next nodes that were not asked about, the next one first.
    fn unasked(&self) -> Vec<usize> {
        self.steps
            .iter()
            .enumerate()
            .rev()
            .filter(|(_, step)| !step.asked)
            .map(|(place, _)| place)
            .take(AHEAD)
            .collect()
    }

    /// Notes the answer of the node at `place`. The places before it stay valid.
    fn answer(&mut self, place: usize, label: Option<(String, String)>, children: Vec<Object>) {
        if let Some(step) = self.steps.get_mut(place) {
            step.asked = true;
            step.label = label;
            let parent = step.id;
            self.insert(place, Some(parent), children);
        }
    }

    /// Puts `children` where they come right after the node that is at `place` now.
    fn insert(&mut self, place: usize, parent: Option<usize>, children: Vec<Object>) {
        let mut steps = Vec::with_capacity(children.len());
        for object in children {
            steps.push(Step {
                id: self.ids,
                parent,
                object,
                label: None,
                asked: false,
            });
            self.ids += 1;
        }
        drop(self.steps.splice(place..place, steps.into_iter().rev()));
    }
}

/// The nodes below one, and that one first: each before what is below it, and that before
/// its siblings.
pub(crate) struct Walk<'a> {
    bus: &'a zbus::Connection,
    coming: Coming<atspi::ObjectRefOwned>,
}

impl<'a> Walk<'a> {
    pub(crate) fn new(bus: &'a zbus::Connection, top: atspi::ObjectRefOwned) -> Self {
        Self {
            bus,
            coming: Coming::new(top),
        }
    }

    pub(crate) async fn next(&mut self) -> Option<Step<atspi::ObjectRefOwned>> {
        if !self.coming.steps.last()?.asked {
            let places = self.coming.unasked();
            let questions = places
                .iter()
                .filter_map(|place| self.coming.steps.get(*place))
                .map(|step| ask(self.bus, &step.object));
            let answers = futures::future::join_all(questions).await;
            for (place, answer) in places.into_iter().zip(answers) {
                let (label, children) = answer.unwrap_or_default();
                self.coming.answer(place, label, children);
            }
        }
        self.coming.steps.pop()
    }
}

type Answer = (Option<(String, String)>, Vec<atspi::ObjectRefOwned>);

/// Name and role of a node, and its children. None when it is gone.
async fn ask(bus: &zbus::Connection, object: &atspi::ObjectRefOwned) -> Option<Answer> {
    let node = object.as_accessible_proxy(bus).await.ok()?;
    let (name, role, children) =
        futures::future::join3(node.name(), node.get_role_name(), node.get_children()).await;
    let label = role.ok().map(|role| (name.unwrap_or_default(), role));
    Some((label, children.unwrap_or_default()))
}

#[cfg(test)]
mod tests {
    use super::{AHEAD, Coming};

    /// The children of each node of a page: 20 paragraphs with a word each, a list with
    /// rows that hold a button, and a node that does not answer.
    fn children(node: &str) -> Vec<String> {
        let numbered = |kind: &str, count: usize| -> Vec<String> {
            (1..=count).map(|n| format!("{node}/{kind}{n}")).collect()
        };
        match node.rsplit('/').next().unwrap_or_default() {
            "page" => {
                let mut below = numbered("p", 20);
                below.extend(numbered("list", 1));
                below.extend(numbered("gone", 1));
                below.extend(numbered("last", 1));
                below
            }
            "list1" => numbered("row", 3),
            kind if kind.starts_with('p') => numbered("word", 1),
            kind if kind.starts_with("row") => numbered("button", 2),
            _ => Vec::new(),
        }
    }

    fn in_document_order(node: &str, order: &mut Vec<String>) {
        order.push(node.to_owned());
        for child in children(node) {
            in_document_order(&child, order);
        }
    }

    #[test]
    fn nodes_asked_about_ahead_still_come_in_document_order() {
        let mut coming = Coming::new("page".to_owned());
        let (mut order, mut parents, mut rounds) = (Vec::new(), Vec::new(), 0);
        while let Some(next) = coming.steps.last() {
            if !next.asked {
                rounds += 1;
                let places = coming.unasked();
                assert!(places.len() <= AHEAD);
                assert_eq!(places.first(), Some(&(coming.steps.len() - 1)));
                for place in places {
                    let node = coming.steps[place].object.clone();
                    let label = (!node.contains("gone")).then(|| (node.clone(), String::new()));
                    coming.answer(place, label, children(&node));
                }
            }
            let Some(step) = coming.steps.pop() else {
                break;
            };
            assert_eq!(step.label.is_none(), step.object.contains("gone"));
            parents.push((step.id, step.parent));
            order.push(step.object);
        }
        let mut expected = Vec::new();
        in_document_order("page", &mut expected);
        assert_eq!(order, expected);
        // The first node has to be asked about alone.
        assert_eq!(order.len(), 53);
        assert_eq!(rounds, 8, "rounds of questions");
        // Each node names the step of the node it is below.
        for ((_, parent), node) in parents.iter().zip(&order) {
            let above = parent.and_then(|parent| {
                parents
                    .iter()
                    .position(|(id, _)| *id == parent)
                    .map(|at| order[at].clone())
            });
            assert_eq!(
                above.as_deref(),
                node.rsplit_once('/').map(|(above, _)| above)
            );
        }
    }
}
