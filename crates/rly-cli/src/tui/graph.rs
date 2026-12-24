//! Lane layout of the State DAG: which columns a row occupies and how its links are drawn.
//!
//! Every link in the picture is a real parent link. Lanes are therefore given out per line of
//! descent rather than per workspace: after a rewind one workspace has two of them.

use std::collections::HashSet;

use rly_core::StateNode;

const UP: u8 = 1;
const DOWN: u8 = 2;
const LEFT: u8 = 4;
const RIGHT: u8 = 8;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GraphRow {
    /// Index into the node slice the layout was built from.
    pub index: usize,
    /// Lane that holds the node itself.
    pub lane: usize,
    /// Link directions per character cell; lanes sit on the even cells.
    cells: Vec<u8>,
    /// A parent exists that is not part of the node slice.
    pub parent_missing: bool,
}

impl GraphRow {
    /// The row's links as text, with `node` at the node's own cell.
    pub fn text(&self, node: char, ascii: bool) -> String {
        self.cells
            .iter()
            .enumerate()
            .map(|(cell, links)| {
                if cell == self.lane * 2 {
                    node
                } else {
                    link_char(*links, ascii)
                }
            })
            .collect()
    }
}

/// Rows newest first for `nodes` given oldest first.
pub fn layout(nodes: &[StateNode]) -> Vec<GraphRow> {
    let known: HashSet<&str> = nodes.iter().map(|n| n.id.as_str()).collect();
    let mut drawn: HashSet<&str> = HashSet::new();
    // For each lane, the parent it is waiting to reach.
    let mut lanes: Vec<Option<&str>> = Vec::new();
    // Lane of the node in the row above when its line ended there. Another line must not start
    // right below it: that would look like a parent link.
    let mut ended = None;
    let mut rows = Vec::with_capacity(nodes.len());

    for (index, node) in nodes.iter().enumerate().rev() {
        let id = node.id.as_str();
        drawn.insert(id);
        let before = lanes.clone();
        let waiting: Vec<usize> = (0..lanes.len()).filter(|l| lanes[*l] == Some(id)).collect();
        let lane = waiting
            .first()
            .copied()
            .unwrap_or_else(|| free_lane(&mut lanes, ended));
        for l in &waiting {
            lanes[*l] = None;
        }
        let mut joined: Vec<usize> = waiting.into_iter().skip(1).collect();

        let mut own_lane_used = false;
        for parent in &node.parents {
            let parent = parent.as_str();
            // A parent already drawn above (clock skew) cannot be linked downwards.
            if !known.contains(parent) || drawn.contains(parent) {
                continue;
            }
            if let Some(existing) = lanes.iter().position(|l| *l == Some(parent)) {
                // Two lanes may wait for one parent; only a second parent joins sideways.
                if own_lane_used {
                    joined.push(existing);
                    continue;
                }
            }
            if own_lane_used {
                let extra = free_lane(&mut lanes, None);
                lanes[extra] = Some(parent);
                joined.push(extra);
            } else {
                if lanes.len() <= lane {
                    lanes.resize(lane + 1, None);
                }
                lanes[lane] = Some(parent);
                own_lane_used = true;
            }
        }

        let width = before.len().max(lanes.len()).max(lane + 1);
        let mut cells = vec![0u8; width * 2 - 1];
        for l in 0..width {
            if before.get(l).copied().flatten().is_some() {
                cells[l * 2] |= UP;
            }
            if lanes.get(l).copied().flatten().is_some() {
                cells[l * 2] |= DOWN;
            }
        }
        for other in joined {
            let (from, to) = (lane.min(other) * 2, lane.max(other) * 2);
            cells[from] |= RIGHT;
            cells[to] |= LEFT;
            for cell in &mut cells[from + 1..to] {
                *cell |= LEFT | RIGHT;
            }
        }
        rows.push(GraphRow {
            index,
            lane,
            cells,
            parent_missing: node.parents.iter().any(|p| !known.contains(p.as_str())),
        });
        ended = (!own_lane_used).then_some(lane);
        while lanes.last() == Some(&None) {
            lanes.pop();
        }
    }
    rows
}

/// The first unused lane other than `avoid`.
fn free_lane(lanes: &mut Vec<Option<&str>>, avoid: Option<usize>) -> usize {
    let lane = (0..)
        .find(|l| Some(*l) != avoid && lanes.get(*l).copied().flatten().is_none())
        .unwrap_or(lanes.len());
    if lanes.len() <= lane {
        lanes.resize(lane + 1, None);
    }
    lane
}

fn link_char(links: u8, ascii: bool) -> char {
    let vertical = links & (UP | DOWN) != 0;
    let horizontal = links & (LEFT | RIGHT) != 0;
    if ascii {
        return match (vertical, horizontal) {
            (false, false) => ' ',
            (true, false) => '|',
            (false, true) => '-',
            (true, true) => '+',
        };
    }
    const UP_DOWN: u8 = UP | DOWN;
    const LEFT_RIGHT: u8 = LEFT | RIGHT;
    match (links & UP_DOWN, links & LEFT_RIGHT) {
        (0, 0) => ' ',
        (_, 0) => '│',
        (0, _) => '─',
        (UP, LEFT) => '╯',
        (UP, RIGHT) => '╰',
        (DOWN, LEFT) => '╮',
        (DOWN, RIGHT) => '╭',
        (UP, _) => '┴',
        (DOWN, _) => '┬',
        (_, LEFT) => '┤',
        (_, RIGHT) => '├',
        _ => '┼',
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::fixture::node;

    fn draw(nodes: &[StateNode], ascii: bool) -> Vec<String> {
        layout(nodes)
            .iter()
            .map(|row| {
                let node = &nodes[row.index].id;
                format!("{} {node}", row.text('*', ascii).trim_end())
            })
            .collect()
    }

    #[test]
    fn a_fork_joins_its_parent_and_both_lines_go_on() {
        let nodes = [
            node("a1", "ws-a", &[]),
            node("a2", "ws-a", &["a1"]),
            node("b1", "ws-b", &["a1"]),
            node("a3", "ws-a", &["a2"]),
        ];
        assert_eq!(draw(&nodes, false), ["* a3", "│ * b1", "* │ a2", "*─╯ a1"]);
        assert_eq!(draw(&nodes, true), ["* a3", "| * b1", "* | a2", "*-+ a1"]);
    }

    #[test]
    fn a_merge_links_both_parents() {
        let nodes = [
            node("base", "ws-a", &[]),
            node("a", "ws-a", &["base"]),
            node("b", "ws-b", &["base"]),
            node("m", "ws-a", &["a", "b"]),
        ];
        assert_eq!(draw(&nodes, false), ["*─╮ m", "│ * b", "* │ a", "*─╯ base"]);
    }

    #[test]
    fn a_join_crosses_the_lanes_in_between() {
        let nodes = [
            node("r1", "ws-a", &[]),
            node("r2", "ws-b", &[]),
            node("c", "ws-c", &["r1"]),
            node("b", "ws-b", &["r2"]),
            node("a", "ws-a", &["r1"]),
        ];
        assert_eq!(
            draw(&nodes, false),
            ["* a", "│ * b", "│ │ * c", "│ * │ r2", "*───╯ r1"]
        );
        // The same join while the lane in between is still going.
        let crossed = [
            nodes[1].clone(),
            nodes[0].clone(),
            nodes[2].clone(),
            nodes[3].clone(),
            nodes[4].clone(),
        ];
        assert_eq!(draw(&crossed, false)[3], "*─┼─╯ r1");
    }

    #[test]
    fn a_rewind_does_not_link_the_abandoned_node() {
        let nodes = [
            node("a1", "ws-a", &[]),
            node("abandoned", "ws-a", &["a1"]),
            node("a2", "ws-a", &["a1"]),
        ];
        assert_eq!(draw(&nodes, false), ["* a2", "│ * abandoned", "*─╯ a1"]);
    }

    #[test]
    fn unrelated_nodes_are_never_drawn_as_a_link() {
        let nodes = [
            node("a1", "ws-a", &[]),
            node("fork", "ws-b", &["a1"]),
            node("other", "ws-c", &[]),
            node("another", "ws-d", &[]),
        ];
        assert_eq!(
            draw(&nodes, false),
            ["* another", "  * other", "* fork", "* a1"]
        );
    }

    #[test]
    fn missing_and_misordered_parents_leave_no_dangling_lines() {
        let nodes = [
            node("late", "ws-a", &["early"]),
            node("early", "ws-a", &["cut-off"]),
        ];
        let rows = layout(&nodes);
        assert_eq!(draw(&nodes, false), ["* early", "  * late"]);
        assert!(rows[0].parent_missing);
        assert!(!rows[1].parent_missing);
        assert!(layout(&[]).is_empty());
    }
}
