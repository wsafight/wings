//! Static call-chain accounting over the SCC-condensed call graph.
//!
//! Managed functions may recurse, and recursion is bounded dynamically (step,
//! native-stack, and shadow-root budgets all fault at runtime). What static
//! validation can and must enforce is the worst case of the *acyclic* portion
//! of the call graph: a long non-recursive chain consumes its native-stack and
//! shadow-root budget whether or not some callee eventually recurses.
//!
//! Plain DFS "reaches a cycle => unverifiable" accounting fails here: one
//! recursive leaf infects every caller with `None`, so an arbitrarily deep
//! acyclic chain ending in a tiny self-recursive function escapes the depth
//! (32) and shadow-root ([`crate::MAX_SHADOW_ROOTS`]) limits entirely.
//!
//! The fix is Tarjan condensation: edges *inside* a strongly connected
//! component are recursion and contribute a single entry, while edges
//! *between* components form a DAG whose costs accumulate exactly. Because the
//! condensation is a DAG, every function receives a definite static cost and
//! cycle contamination cannot skip validation.

/// Returns the strongly connected components of a call graph given as
/// successor lists, each component as its member indices.
///
/// Components are emitted in reverse topological order of the condensation:
/// every edge between distinct components points from a higher-numbered
/// component to a lower-numbered one, so iterating components in emitted order
/// visits callees before their callers.
pub fn strongly_connected_components(edges: &[Vec<usize>]) -> Vec<Vec<usize>> {
    let n = edges.len();
    const UNVISITED: usize = usize::MAX;
    let mut index = vec![UNVISITED; n];
    let mut lowlink = vec![0usize; n];
    let mut on_stack = vec![false; n];
    let mut node_stack = Vec::new();
    let mut components = Vec::new();
    let mut next_index = 0usize;

    // Iterative Tarjan: recursion depth is bounded by the node count either
    // way, but managed graphs are validated on behalf of a runtime that must
    // never rely on host recursion for correctness.
    let mut frames: Vec<(usize, usize)> = Vec::new();
    for start in 0..n {
        if index[start] != UNVISITED {
            continue;
        }
        index[start] = next_index;
        lowlink[start] = next_index;
        next_index += 1;
        node_stack.push(start);
        on_stack[start] = true;
        frames.push((start, 0));

        while let Some(frame) = frames.last_mut() {
            let u = frame.0;
            if frame.1 < edges[u].len() {
                let v = edges[u][frame.1];
                frame.1 += 1;
                if v >= n {
                    continue;
                }
                if index[v] == UNVISITED {
                    index[v] = next_index;
                    lowlink[v] = next_index;
                    next_index += 1;
                    node_stack.push(v);
                    on_stack[v] = true;
                    frames.push((v, 0));
                } else if on_stack[v] {
                    lowlink[u] = lowlink[u].min(index[v]);
                }
            } else {
                let u = frames.pop().expect("frame").0;
                if let Some(&(parent, _)) = frames.last() {
                    lowlink[parent] = lowlink[parent].min(lowlink[u]);
                }
                if lowlink[u] == index[u] {
                    let mut component = Vec::new();
                    while let Some(member) = node_stack.pop() {
                        on_stack[member] = false;
                        component.push(member);
                        if member == u {
                            break;
                        }
                    }
                    components.push(component);
                }
            }
        }
    }
    components
}

/// Computes the worst-case static cost of the acyclic call chain starting at
/// each function: `weight(f)` plus the maximum cost of callees in *other*
/// components. Edges within a component are recursion, contribute a single
/// entry, and are bounded dynamically at runtime.
///
/// Passing a constant weight of 1 yields static chain depths; passing each
/// function's shadow-root capacity yields static root consumption. In both
/// cases a recursive function still counts its own entry, so callers feeding
/// into recursion never have their acyclic prefix skipped.
pub fn acyclic_chain_costs(edges: &[Vec<usize>], weights: &[usize]) -> Vec<usize> {
    let n = edges.len();
    debug_assert_eq!(weights.len(), n);
    let mut component_of = vec![usize::MAX; n];
    let components = strongly_connected_components(edges);
    for (component, members) in components.iter().enumerate() {
        for &member in members {
            component_of[member] = component;
        }
    }
    // Components are emitted in reverse topological order, so every
    // cross-component callee already has its cost when its callers are
    // processed.
    let mut cost = vec![0usize; n];
    for (component, members) in components.iter().enumerate() {
        let mut scc_out = 0usize;
        for &member in members {
            for &target in &edges[member] {
                if target < n && component_of[target] != component {
                    scc_out = scc_out.max(cost[target]);
                }
            }
        }
        for &member in members {
            cost[member] = weights[member].saturating_add(scc_out);
        }
    }
    cost
}

#[cfg(test)]
mod tests {
    use super::*;

    fn edges(lists: &[&[usize]]) -> Vec<Vec<usize>> {
        lists.iter().map(|list| list.to_vec()).collect()
    }

    #[test]
    fn acyclic_chain_costs_count_edges_exactly() {
        // 0 -> 1 -> 2 -> 3 (leaf)
        let graph = edges(&[&[1], &[2], &[3], &[]]);
        let unit = vec![1usize; 4];
        assert_eq!(acyclic_chain_costs(&graph, &unit), vec![4, 3, 2, 1]);
    }

    #[test]
    fn recursion_does_not_contaminate_acyclic_prefixes() {
        // 0 -> 1 -> 2 -> 3, and 3 is self-recursive: the chain cost must
        // still count the three acyclic edges plus the recursive entry.
        let graph = edges(&[&[1], &[2], &[3], &[3]]);
        let unit = vec![1usize; 4];
        assert_eq!(acyclic_chain_costs(&graph, &unit), vec![4, 3, 2, 1]);
    }

    #[test]
    fn mutual_recursion_costs_one_entry_plus_outgoing() {
        // {0, 1} mutually recursive, 0 also calls the leaf chain 2 -> 3.
        let graph = edges(&[&[1, 2], &[0], &[3], &[]]);
        let unit = vec![1usize; 4];
        let costs = acyclic_chain_costs(&graph, &unit);
        // 0 counts itself plus the best outgoing chain (2 -> 3).
        assert_eq!(costs[0], 3);
        // 1 can reach the same outgoing chain via 0 inside the shared SCC.
        assert_eq!(costs[1], 3);
        assert_eq!(costs[2], 2);
        assert_eq!(costs[3], 1);
    }

    #[test]
    fn weights_accumulate_per_frame() {
        let graph = edges(&[&[1], &[1]]);
        assert_eq!(acyclic_chain_costs(&graph, &[10, 20]), vec![30, 20]);
    }

    #[test]
    fn parallel_edges_take_the_maximum() {
        // 0 -> 1 and 0 -> 2 -> 3: the deeper branch wins.
        let graph = edges(&[&[1, 2], &[], &[3], &[]]);
        let unit = vec![1usize; 4];
        assert_eq!(acyclic_chain_costs(&graph, &unit), vec![3, 1, 2, 1]);
    }
}
