//! The cyclic-garbage census of an explicit collection: how many of the objects a major
//! collection is about to free CPython's cycle collector would have found.
//!
//! CPython frees acyclic garbage by reference counting as soon as it becomes garbage, so
//! `gc.collect()` reports only the objects that lie on a reference cycle among the garbage
//! or are reachable from one: the cycle keeps them alive until the cycle collector runs. A
//! tracing collector frees both kinds together; the census tells them apart afterwards by
//! computing the strongly connected components of the dead objects' reference graph
//! (Tarjan's algorithm, iterative) and counting what the cyclic components reach.

use core::ptr::NonNull;
use std::collections::HashMap;

use abi::GcHeader;

use super::Heap;
use crate::trace::Tracer;

/// Marks a node Tarjan's algorithm has not visited yet.
const UNVISITED: u32 = u32::MAX;

impl Heap {
    /// The census of the collection being finished: the dead objects (those the sweep is
    /// about to free) that are on a reference cycle among the dead objects or reachable
    /// from one, counting only Python objects that refer to other objects (CPython's cycle
    /// collector tracks containers only; a `str` or an `int` is never counted).
    ///
    /// Returns those objects, in heap order. Runs between the final marking and the sweep of
    /// a major collection. Its cost is proportional to the heap walk the sweep does anyway
    /// plus the dead objects' edges.
    pub(super) fn cyclic_garbage(&self) -> Vec<NonNull<GcHeader>> {
        let dead: Vec<NonNull<GcHeader>> = self
            .arenas
            .objects(self.all_cursors())
            .chain(self.large.objects())
            .filter(|object| !self.is_marked(object.addr().get()))
            .collect();
        if dead.is_empty() {
            return Vec::new();
        }
        let index: HashMap<usize, u32> = dead
            .iter()
            .enumerate()
            .map(|(position, object)| (object.addr().get(), node(position)))
            .collect();
        // The dead-to-dead edges in compressed rows; `container[i]` records whether node `i`
        // reports any reference besides its type.
        let mut starts = Vec::with_capacity(dead.len() + 1);
        let mut edges = Vec::new();
        let mut container = Vec::with_capacity(dead.len());
        let mut tracer = Tracer::for_census();
        for &object in &dead {
            starts.push(node(edges.len()));
            self.trace_fields(object, &mut tracer);
            container.push(!tracer.is_empty());
            // SAFETY: allocated objects start with a header written at allocation.
            tracer.object(unsafe { object.as_ref() }.ty());
            edges.extend(
                tracer
                    .drain()
                    .filter_map(|referent| index.get(&referent.addr().get()).copied()),
            );
        }
        starts.push(node(edges.len()));
        let graph = Graph {
            starts: &starts,
            edges: &edges,
        };
        let cyclic = graph.cyclic_nodes();
        let reached = graph.reachable_from(&cyclic);
        dead.iter()
            .zip(&reached)
            .zip(&container)
            .filter(|((object, reached), container)| {
                // SAFETY: as above.
                let python = !unsafe { object.as_ref() }.ty().is_null();
                **reached && **container && python
            })
            .map(|((object, _), _)| *object)
            .collect()
    }
}

/// A node number: the position of a dead object in the census.
fn node(position: usize) -> u32 {
    u32::try_from(position).expect("fewer than 2**32 dead objects")
}

/// The dead objects' reference graph in compressed rows: node `i`'s successors are
/// `edges[starts[i]..starts[i + 1]]`.
struct Graph<'a> {
    starts: &'a [u32],
    edges: &'a [u32],
}

impl Graph<'_> {
    /// The successors of `node`.
    fn successors(&self, node: u32) -> &[u32] {
        let node = node as usize;
        &self.edges[self.starts[node] as usize..self.starts[node + 1] as usize]
    }

    /// The number of nodes.
    const fn len(&self) -> usize {
        self.starts.len() - 1
    }

    /// Per node, whether it lies on a cycle: its strongly connected component has more than
    /// one node, or it refers to itself. Tarjan's algorithm with an explicit call stack, so
    /// a long chain of dead objects cannot overflow the native stack.
    fn cyclic_nodes(&self) -> Vec<bool> {
        let count = self.len();
        let mut order = vec![UNVISITED; count];
        let mut low = vec![0_u32; count];
        let mut on_stack = vec![false; count];
        let mut cyclic = vec![false; count];
        let mut stack: Vec<u32> = Vec::new();
        // Frames of the depth-first search: a node and the position of its next edge.
        let mut calls: Vec<(u32, usize)> = Vec::new();
        let mut next_order = 0_u32;
        for root in 0..count {
            if order[root] != UNVISITED {
                continue;
            }
            calls.push((node(root), 0));
            while let Some(&(current, edge)) = calls.last() {
                let at = current as usize;
                if edge == 0 && order[at] == UNVISITED {
                    order[at] = next_order;
                    low[at] = next_order;
                    next_order += 1;
                    stack.push(current);
                    on_stack[at] = true;
                }
                if let Some(&next) = self.successors(current).get(edge) {
                    if let Some(frame) = calls.last_mut() {
                        frame.1 = edge + 1;
                    }
                    let target = next as usize;
                    if next == current {
                        cyclic[at] = true;
                    }
                    if order[target] == UNVISITED {
                        calls.push((next, 0));
                    } else if on_stack[target] {
                        low[at] = low[at].min(order[target]);
                    }
                    continue;
                }
                calls.pop();
                if let Some(&(parent, _)) = calls.last() {
                    let parent = parent as usize;
                    low[parent] = low[parent].min(low[at]);
                }
                if low[at] == order[at] {
                    let mut members = 0_usize;
                    let bottom = stack
                        .iter()
                        .rposition(|&member| member == current)
                        .expect("a component root is on the stack");
                    for &member in &stack[bottom..] {
                        on_stack[member as usize] = false;
                        members += 1;
                    }
                    if members > 1 {
                        for &member in &stack[bottom..] {
                            cyclic[member as usize] = true;
                        }
                    }
                    stack.truncate(bottom);
                }
            }
        }
        cyclic
    }

    /// Per node, whether it is reachable from a node in `roots` (the roots included).
    fn reachable_from(&self, roots: &[bool]) -> Vec<bool> {
        let mut reached = roots.to_vec();
        let mut pending: Vec<u32> = (0..self.len())
            .filter(|&position| roots[position])
            .map(node)
            .collect();
        while let Some(current) = pending.pop() {
            for &next in self.successors(current) {
                if !reached[next as usize] {
                    reached[next as usize] = true;
                    pending.push(next);
                }
            }
        }
        reached
    }
}

#[cfg(test)]
mod tests {
    use super::Graph;

    /// The cyclic nodes and the nodes they reach in a graph given as successor lists.
    fn census(successors: &[&[u32]]) -> (Vec<bool>, Vec<bool>) {
        let mut starts = vec![0];
        let mut edges = Vec::new();
        for row in successors {
            edges.extend_from_slice(row);
            starts.push(u32::try_from(edges.len()).expect("small graph"));
        }
        let graph = Graph {
            starts: &starts,
            edges: &edges,
        };
        let cyclic = graph.cyclic_nodes();
        let reached = graph.reachable_from(&cyclic);
        (cyclic, reached)
    }

    #[test]
    fn acyclic_garbage_is_not_cyclic() {
        // 0 -> 1 -> 2, 0 -> 2: a DAG.
        let (cyclic, reached) = census(&[&[1, 2], &[2], &[]]);
        assert_eq!(cyclic, [false; 3]);
        assert_eq!(reached, [false; 3]);
    }

    #[test]
    fn cycles_and_what_they_reach_are_counted_but_not_their_referrers() {
        // 0 -> 1 <-> 2 -> 3, 4 -> 4 (a self-reference).
        let (cyclic, reached) = census(&[&[1], &[2], &[1, 3], &[], &[4]]);
        assert_eq!(cyclic, [false, true, true, false, true]);
        assert_eq!(reached, [false, true, true, true, true]);
    }

    #[test]
    fn a_long_chain_into_a_cycle_needs_no_recursion() {
        let length = 1_000_000_u32;
        let rows: Vec<Vec<u32>> = (0..length)
            .map(|position| vec![(position + 1) % length])
            .collect();
        let rows: Vec<&[u32]> = rows.iter().map(Vec::as_slice).collect();
        let (cyclic, reached) = census(&rows);
        assert!(cyclic.iter().all(|&on_cycle| on_cycle));
        assert!(reached.iter().all(|&found| found));
    }
}
