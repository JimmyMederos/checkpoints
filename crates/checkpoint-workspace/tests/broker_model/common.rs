use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fmt::{self, Debug};
use std::hash::Hash;

#[derive(Clone, Debug)]
pub struct Step<S> {
    pub action: &'static str,
    pub next: S,
}

pub struct Report<S> {
    pub states: Vec<S>,
    pub edges: usize,
    pub labels: BTreeMap<&'static str, usize>,
    parents: Vec<Option<(usize, &'static str)>>,
}

impl<S> Debug for Report<S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FixedPoint")
            .field("states", &self.states.len())
            .field("edges", &self.edges)
            .field("labels", &self.labels)
            .finish()
    }
}

impl<S> Report<S> {
    pub fn trace_where(&self, predicate: impl Fn(&S) -> bool) -> Option<Vec<&'static str>> {
        let mut cursor = self.states.iter().position(predicate)?;
        let mut trace = Vec::new();
        while let Some((parent, action)) = self.parents[cursor] {
            trace.push(action);
            cursor = parent;
        }
        trace.reverse();
        Some(trace)
    }

    pub fn print(&self, name: &str) {
        println!(
            "MODEL {name}: fixed point; states={} edges={} labels={:?}",
            self.states.len(),
            self.edges,
            self.labels
        );
    }
}

pub struct Failure<S> {
    pub invariant: &'static str,
    pub trace: Vec<&'static str>,
    pub before: S,
    pub after: S,
}

impl<S: Debug> Debug for Failure<S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Counterexample")
            .field("invariant", &self.invariant)
            .field("trace", &self.trace)
            .field("before", &self.before)
            .field("after", &self.after)
            .finish()
    }
}

struct Node<S> {
    state: S,
    parent: Option<(usize, &'static str)>,
}

/// Check *every edge*, including edges to previously visited states. Success
/// requires an empty queue, never a depth limit. Bounds are fail-loud resource
/// limits, not a declaration that unexplored states satisfy the invariant.
pub fn explore<S: Clone + Eq + Hash + Debug>(
    initial: S,
    successors: impl Fn(&S) -> Vec<Step<S>>,
    oracle: impl Fn(&S, &Step<S>) -> Option<&'static str>,
    limit: usize,
) -> Result<Report<S>, Failure<S>> {
    assert!(limit > 0);
    let mut seen = HashMap::from([(initial.clone(), 0)]);
    let mut nodes = vec![Node {
        state: initial,
        parent: None,
    }];
    let mut queue = VecDeque::from([0]);
    let mut edges = 0;
    let mut labels = BTreeMap::new();
    while let Some(index) = queue.pop_front() {
        for step in successors(&nodes[index].state) {
            edges += 1;
            *labels.entry(step.action).or_default() += 1;
            let invariant = oracle(&nodes[index].state, &step).or_else(|| {
                (!seen.contains_key(&step.next) && nodes.len() >= limit)
                    .then_some("state-space limit exceeded")
            });
            if let Some(invariant) = invariant {
                let mut trace = vec![step.action];
                let mut cursor = index;
                while let Some((parent, action)) = nodes[cursor].parent {
                    trace.push(action);
                    cursor = parent;
                }
                trace.reverse();
                return Err(Failure {
                    invariant,
                    trace,
                    before: nodes[index].state.clone(),
                    after: step.next,
                });
            }
            if let Entry::Vacant(entry) = seen.entry(step.next.clone()) {
                let next_index = nodes.len();
                entry.insert(next_index);
                nodes.push(Node {
                    state: step.next,
                    parent: Some((index, step.action)),
                });
                queue.push_back(next_index);
            }
        }
    }
    Ok(Report {
        parents: nodes.iter().map(|node| node.parent).collect(),
        states: nodes.into_iter().map(|node| node.state).collect(),
        edges,
        labels,
    })
}

#[test]
fn explorer_exhausts_cycles_and_checks_edges_to_seen_states() {
    let successors = |s: &u8| {
        vec![Step {
            action: "advance",
            next: (s + 1) % 3,
        }]
    };
    let all = explore(0, successors, |_, _| None, 3).unwrap();
    assert_eq!(all.states, vec![0, 1, 2]);
    assert_eq!(all.edges, 3);
    let failure = explore(
        0,
        successors,
        |before, step| (*before == 2 && step.next == 0).then_some("back edge observed"),
        3,
    )
    .unwrap_err();
    assert_eq!(failure.invariant, "back edge observed");
    assert_eq!(failure.trace, vec!["advance"; 3]);
}

#[test]
fn explorer_refuses_a_cutoff_instead_of_reporting_success() {
    let failure = explore(
        0_u8,
        |s| {
            vec![Step {
                action: "advance",
                next: s + 1,
            }]
        },
        |_, _| None,
        2,
    )
    .unwrap_err();
    assert_eq!(failure.invariant, "state-space limit exceeded");
    assert_eq!(failure.trace, vec!["advance"; 2]);
}
