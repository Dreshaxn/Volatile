/*---------------------------------------------------------------------------------------------
 *  Copyright (c) Microsoft Corporation. All rights reserved.
 *  Licensed under the MIT License. See License.txt in the project root for license information.
 *--------------------------------------------------------------------------------------------*/

//! Dependency ranking as specified in sections 1 to 4 of CodeSomething's analyzer V1 handoff.
//!
//! A dependency scores the weight of the strongest last arrow on a shortest route, divided by the
//! length of that route, plus a bonus when several selected symbols reach it. Every score is kept
//! as an integer multiple of 1/6, so sorting never compares rounded values.

use std::collections::{BTreeMap, HashMap, VecDeque};

use serde::Serialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum EdgeKind {
    Calls,
    Imports,
    Instantiates,
    Reads,
    UsesType,
    Writes,
}

impl EdgeKind {
    pub fn weight(self) -> u32 {
        match self {
            Self::Calls => 10,
            Self::Instantiates => 9,
            Self::Writes => 8,
            Self::Reads => 7,
            Self::UsesType => 4,
            Self::Imports => 2,
        }
    }
}

/// A node in definition order: relative path bytes, start byte, then id.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct RankNode {
    pub path: String,
    pub start: usize,
    pub id: String,
}

#[derive(Debug, Clone)]
pub struct RankEdge {
    pub source: String,
    pub target: String,
    pub kind: EdgeKind,
    /// Position of the reference in the source symbol, which fixes the visiting order.
    pub offset: usize,
}

#[derive(Debug, Clone, Copy)]
pub struct RankLimits {
    pub max_depth: usize,
    pub max_discovered: usize,
    pub max_ranked: usize,
}

impl Default for RankLimits {
    fn default() -> Self {
        Self {
            max_depth: 3,
            max_discovered: 1_000,
            max_ranked: 50,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RankedDependency {
    pub symbol_id: String,
    pub depth: usize,
    pub weight: u32,
    pub reachable_from: Vec<String>,
    pub score: f64,
    pub path_ids: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RankWarning {
    pub code: &'static str,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Ranking {
    pub roots: Vec<String>,
    pub ranking: Vec<RankedDependency>,
    pub warnings: Vec<RankWarning>,
    pub truncated: bool,
}

/// How one root reaches one node.
struct Reach {
    depth: usize,
    weight: u32,
    previous: Option<usize>,
}

pub fn rank(
    nodes: &[RankNode],
    edges: &[RankEdge],
    selected: &[String],
    limits: RankLimits,
) -> Ranking {
    let mut ordered = nodes.iter().collect::<Vec<_>>();
    ordered.sort();
    let index_of = ordered
        .iter()
        .enumerate()
        .map(|(index, node)| (node.id.as_str(), index))
        .collect::<HashMap<_, _>>();

    let mut outgoing = vec![Vec::<(usize, usize, EdgeKind)>::new(); ordered.len()];
    for edge in edges {
        if let (Some(source), Some(target)) = (
            index_of.get(edge.source.as_str()),
            index_of.get(edge.target.as_str()),
        ) {
            outgoing[*source].push((edge.offset, *target, edge.kind));
        }
    }
    for targets in &mut outgoing {
        // Kinds are declared alphabetically, so this breaks the last tie by relationship name.
        targets.sort();
        targets.dedup();
    }

    let mut warnings = Vec::new();
    let mut roots = Vec::new();
    for id in selected {
        match index_of.get(id.as_str()) {
            Some(index) => roots.push(*index),
            None => {
                let warning = RankWarning {
                    code: "MISSING_ROOT",
                    message: format!("{id} is not a known symbol"),
                };
                if !warnings.contains(&warning) {
                    warnings.push(warning);
                }
            }
        }
    }
    roots.sort_unstable();
    roots.dedup();

    let mut reached = HashMap::<(usize, usize), Reach>::new();
    let mut discovered = BTreeMap::<usize, ()>::new();
    let mut skipped = false;
    let mut queue = VecDeque::new();
    for root in &roots {
        reached.insert(
            (*root, *root),
            Reach {
                depth: 0,
                weight: 0,
                previous: None,
            },
        );
        queue.push_back((*root, *root));
    }
    while let Some((root, node)) = queue.pop_front() {
        let depth = reached[&(root, node)].depth;
        if depth >= limits.max_depth {
            continue;
        }
        for (_, target, kind) in &outgoing[node] {
            if let Some(existing) = reached.get_mut(&(root, *target)) {
                // An equally short route with a stronger last arrow explains the score better.
                if existing.depth == depth + 1 && kind.weight() > existing.weight {
                    existing.weight = kind.weight();
                    existing.previous = Some(node);
                }
                continue;
            }
            // Roots are free: they consume neither the discovery nor the display budget.
            if roots.binary_search(target).is_err() && !discovered.contains_key(target) {
                if discovered.len() >= limits.max_discovered {
                    skipped = true;
                    continue;
                }
                discovered.insert(*target, ());
            }
            reached.insert(
                (root, *target),
                Reach {
                    depth: depth + 1,
                    weight: kind.weight(),
                    previous: Some(node),
                },
            );
            queue.push_back((root, *target));
        }
    }

    let mut scored = Vec::with_capacity(discovered.len());
    for node in discovered.keys() {
        let reaching = roots
            .iter()
            .filter(|root| reached.contains_key(&(**root, *node)))
            .copied()
            .collect::<Vec<_>>();
        // The first root wins ties, because roots are visited in definition order.
        let best = reaching
            .iter()
            .copied()
            .min_by_key(|root| {
                let reach = &reached[&(*root, *node)];
                (reach.depth, std::cmp::Reverse(reach.weight))
            })
            .expect("a discovered node is reached by the root that discovered it");
        let reach = &reached[&(best, *node)];
        let bonus = 2 * (reaching.len() as u32 - 1).min(3);
        // Depths 1 to 3 divide 6 exactly. Deeper custom limits fall back to rounding down.
        let key = reach.weight * 6 / reach.depth as u32 + bonus * 6;

        let mut path = vec![*node];
        let mut current = *node;
        while let Some(previous) = reached[&(best, current)].previous {
            path.push(previous);
            current = previous;
        }
        path.reverse();
        scored.push((key, reach.depth, *node, reach.weight, reaching, path));
    }
    scored.sort_by(|left, right| {
        right
            .0
            .cmp(&left.0)
            .then(left.1.cmp(&right.1))
            .then(left.2.cmp(&right.2))
    });

    if skipped {
        warnings.push(RankWarning {
            code: "DISCOVERY_LIMIT",
            message: format!(
                "Stopped discovering dependencies after {}",
                limits.max_discovered
            ),
        });
    }
    let omitted = scored.len() > limits.max_ranked;
    if omitted {
        warnings.push(RankWarning {
            code: "RANK_LIMIT",
            message: format!(
                "Showing the best {} of {} dependencies",
                limits.max_ranked,
                scored.len()
            ),
        });
    }
    let id = |index: usize| ordered[index].id.clone();
    Ranking {
        roots: roots.iter().map(|root| id(*root)).collect(),
        ranking: scored
            .into_iter()
            .take(limits.max_ranked)
            .map(
                |(key, depth, node, weight, reaching, path)| RankedDependency {
                    symbol_id: id(node),
                    depth,
                    weight,
                    reachable_from: reaching.into_iter().map(id).collect(),
                    score: f64::from(key) / 6.0,
                    path_ids: path.into_iter().map(id).collect(),
                },
            )
            .collect(),
        warnings,
        truncated: skipped || omitted,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Builds nodes named by the characters or words before `:`, in file order.
    fn graph(edges: &[(&str, &str, EdgeKind)], order: &[&str]) -> (Vec<RankNode>, Vec<RankEdge>) {
        let nodes = order
            .iter()
            .enumerate()
            .map(|(index, id)| RankNode {
                path: "orders.py".into(),
                start: index,
                id: (*id).into(),
            })
            .collect();
        let edges = edges
            .iter()
            .enumerate()
            .map(|(offset, (source, target, kind))| RankEdge {
                source: (*source).into(),
                target: (*target).into(),
                kind: *kind,
                offset,
            })
            .collect();
        (nodes, edges)
    }

    fn calls<'a>(pairs: &[(&'a str, &'a str)]) -> Vec<(&'a str, &'a str, EdgeKind)> {
        pairs
            .iter()
            .map(|(source, target)| (*source, *target, EdgeKind::Calls))
            .collect()
    }

    fn select(ids: &[&str]) -> Vec<String> {
        ids.iter().map(|id| (*id).to_owned()).collect()
    }

    fn scores(ranking: &Ranking) -> Vec<(&str, f64)> {
        ranking
            .ranking
            .iter()
            .map(|item| (item.symbol_id.as_str(), item.score))
            .collect()
    }

    /// The sample file of section 1.
    fn orders() -> (Vec<RankNode>, Vec<RankEdge>) {
        graph(
            &calls(&[
                ("checkout", "validate"),
                ("checkout", "save"),
                ("refund", "save"),
                ("save", "connect"),
            ]),
            &["checkout", "refund", "save", "validate", "connect"],
        )
    }

    #[test]
    fn ranks_the_five_documented_selections() {
        let (nodes, edges) = orders();
        let run = |roots: &[&str]| rank(&nodes, &edges, &select(roots), RankLimits::default());

        assert_eq!(
            scores(&run(&["checkout"])),
            [("save", 10.0), ("validate", 10.0), ("connect", 5.0)]
        );
        let both = run(&["checkout", "refund"]);
        assert_eq!(
            scores(&both),
            [("save", 12.0), ("validate", 10.0), ("connect", 7.0)]
        );
        assert_eq!(
            both.ranking[2],
            RankedDependency {
                symbol_id: "connect".into(),
                depth: 2,
                weight: 10,
                reachable_from: select(&["checkout", "refund"]),
                score: 7.0,
                path_ids: select(&["checkout", "save", "connect"]),
            }
        );
        assert_eq!(
            scores(&run(&["checkout", "refund", "save"])),
            [("connect", 14.0), ("validate", 10.0)]
        );
        assert_eq!(
            scores(&run(&["refund"])),
            [("save", 10.0), ("connect", 5.0)]
        );
    }

    #[test]
    fn handles_cycles_depth_and_shared_routes() {
        let (nodes, edges) = graph(
            &calls(&[("A", "A"), ("A", "B"), ("A", "B"), ("B", "A")]),
            &["A", "B"],
        );
        assert_eq!(
            scores(&rank(
                &nodes,
                &edges,
                &select(&["A"]),
                RankLimits::default()
            )),
            [("B", 10.0)]
        );

        let (nodes, edges) = graph(
            &calls(&[("A", "B"), ("A", "C"), ("B", "D"), ("C", "D")]),
            &["A", "B", "C", "D"],
        );
        assert_eq!(
            scores(&rank(
                &nodes,
                &edges,
                &select(&["A"]),
                RankLimits::default()
            ))[2],
            ("D", 5.0)
        );

        let (nodes, edges) = graph(
            &calls(&[("A", "B"), ("B", "C"), ("C", "D"), ("D", "E")]),
            &["A", "B", "C", "D", "E"],
        );
        assert_eq!(
            scores(&rank(
                &nodes,
                &edges,
                &select(&["A"]),
                RankLimits::default()
            )),
            [("B", 10.0), ("C", 5.0), ("D", 10.0 / 3.0)]
        );
    }

    #[test]
    fn a_direct_import_outranks_a_longer_read_by_distance() {
        let (nodes, mut edges) = graph(
            &[("A", "B", EdgeKind::Calls), ("B", "C", EdgeKind::Reads)],
            &["A", "B", "C"],
        );
        let longer = rank(&nodes, &edges, &select(&["A"]), RankLimits::default());
        assert_eq!(scores(&longer)[1], ("C", 3.5));
        edges.push(RankEdge {
            source: "A".into(),
            target: "C".into(),
            kind: EdgeKind::Imports,
            offset: 9,
        });
        let direct = rank(&nodes, &edges, &select(&["A"]), RankLimits::default());
        assert_eq!(scores(&direct)[1], ("C", 2.0));
    }

    #[test]
    fn deduplicates_roots_and_ignores_input_order() {
        let (mut nodes, mut edges) = orders();
        let forward = rank(
            &nodes,
            &edges,
            &select(&["checkout", "refund"]),
            RankLimits::default(),
        );
        nodes.reverse();
        edges.reverse();
        let reversed = rank(
            &nodes,
            &edges,
            &select(&["refund", "checkout"]),
            RankLimits::default(),
        );
        assert_eq!(forward, reversed);

        let duplicate = rank(
            &nodes,
            &edges,
            &select(&["checkout", "checkout", "ghost", "ghost"]),
            RankLimits::default(),
        );
        assert_eq!(scores(&duplicate).len(), 3);
        assert_eq!(duplicate.warnings.len(), 1);
        assert_eq!(duplicate.warnings[0].code, "MISSING_ROOT");
        assert!(!duplicate.truncated);
    }

    #[test]
    fn caps_the_bonus_and_keeps_unrelated_roots_apart() {
        let (nodes, edges) = graph(
            &calls(&[
                ("a", "helper"),
                ("b", "helper"),
                ("c", "helper"),
                ("d", "helper"),
                ("e", "helper"),
                ("f", "other"),
            ]),
            &["a", "b", "c", "d", "e", "f", "helper", "other"],
        );
        let result = rank(
            &nodes,
            &edges,
            &select(&["a", "b", "c", "d", "e", "f"]),
            RankLimits::default(),
        );
        assert_eq!(scores(&result), [("helper", 16.0), ("other", 10.0)]);
        assert_eq!(result.ranking[1].reachable_from, ["f"]);
    }

    #[test]
    fn reports_both_limits() {
        let ids = (0..1_001)
            .map(|index| format!("h{index:04}"))
            .collect::<Vec<_>>();
        let mut order = vec!["A"];
        order.extend(ids.iter().map(String::as_str));
        let pairs = ids.iter().map(|id| ("A", id.as_str())).collect::<Vec<_>>();
        let (nodes, edges) = graph(&calls(&pairs), &order);
        let result = rank(&nodes, &edges, &select(&["A"]), RankLimits::default());
        assert_eq!(result.ranking.len(), 50);
        assert_eq!(result.ranking[0].symbol_id, "h0000");
        assert_eq!(
            result
                .warnings
                .iter()
                .map(|warning| warning.code)
                .collect::<Vec<_>>(),
            ["DISCOVERY_LIMIT", "RANK_LIMIT"]
        );
        assert!(result.truncated);
    }
}
