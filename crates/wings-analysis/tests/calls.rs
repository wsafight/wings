use wings_analysis::calls::acyclic_chain_costs;

fn edges(lists: &[&[usize]]) -> Vec<Vec<usize>> {
    lists.iter().map(|list| list.to_vec()).collect()
}

fn unit(n: usize) -> Vec<usize> {
    vec![1usize; n]
}

#[test]
fn empty_graph_yields_no_costs() {
    assert!(acyclic_chain_costs(&[], &[]).is_empty());
}

#[test]
fn single_node_without_edges_costs_its_weight() {
    let graph = edges(&[&[]]);
    assert_eq!(acyclic_chain_costs(&graph, &[7]), vec![7]);
}

#[test]
fn disconnected_nodes_cost_their_own_weights() {
    let graph = edges(&[&[], &[], &[]]);
    assert_eq!(acyclic_chain_costs(&graph, &[3, 1, 4]), vec![3, 1, 4]);
}

#[test]
fn linear_chain_accumulates_weights_exactly() {
    // 0 -> 1 -> 2 -> 3 -> 4
    let graph = edges(&[&[1], &[2], &[3], &[4], &[]]);
    let weights = [2usize, 4, 8, 16, 32];
    assert_eq!(
        acyclic_chain_costs(&graph, &weights),
        vec![62, 60, 56, 48, 32]
    );
}

#[test]
fn uniform_weights_yield_chain_depth() {
    // 0 -> 1 -> 2 -> 3
    let graph = edges(&[&[1], &[2], &[3], &[]]);
    assert_eq!(acyclic_chain_costs(&graph, &unit(4)), vec![4, 3, 2, 1]);
}

#[test]
fn diamond_takes_maximum_of_branches_not_sum() {
    // 0 -> 1, 0 -> 2, 1 -> 3, 2 -> 3: depth is 3, not 4.
    let graph = edges(&[&[1, 2], &[3], &[3], &[]]);
    assert_eq!(acyclic_chain_costs(&graph, &unit(4)), vec![3, 2, 2, 1]);
}

#[test]
fn asymmetric_branches_take_the_deeper_one() {
    // 0 -> 1 (leaf) and 0 -> 2 -> 3 -> 4: the depth-3 branch wins.
    let graph = edges(&[&[1, 2], &[], &[3], &[4], &[]]);
    assert_eq!(acyclic_chain_costs(&graph, &unit(5)), vec![4, 1, 3, 2, 1]);
}

#[test]
fn self_recursive_leaf_does_not_hide_caller_prefix() {
    // 0 -> 1 -> 2 -> 3 with 3 self-recursive: the acyclic prefix must still
    // count, so every frame up to the recursive entry is charged.
    let graph = edges(&[&[1], &[2], &[3], &[3]]);
    assert_eq!(acyclic_chain_costs(&graph, &unit(4)), vec![4, 3, 2, 1]);
}

#[test]
fn self_recursive_leaf_with_weights_counts_entry_once() {
    let graph = edges(&[&[1], &[1]]);
    assert_eq!(acyclic_chain_costs(&graph, &[10, 20]), vec![30, 20]);
}

#[test]
fn self_recursive_entry_still_reaches_exit() {
    // 0 is self-recursive and also calls the leaf 1.
    let graph = edges(&[&[0, 1], &[]]);
    assert_eq!(acyclic_chain_costs(&graph, &unit(2)), vec![2, 1]);
}

#[test]
fn mutual_recursion_charges_members_once_as_sum() {
    // {0, 1} mutually recursive with weights 3 and 5, exiting into 2 -> 3.
    let graph = edges(&[&[1, 2], &[0], &[3], &[]]);
    let weights = [3usize, 5, 7, 11];
    // Component weight is 3 + 5 = 8, charged once, plus the exit chain 7 + 11.
    assert_eq!(acyclic_chain_costs(&graph, &weights), vec![26, 26, 18, 11]);
}

#[test]
fn mutual_recursion_without_exit_costs_component_weight() {
    let graph = edges(&[&[1], &[0]]);
    assert_eq!(acyclic_chain_costs(&graph, &[4, 6]), vec![10, 10]);
}

#[test]
fn all_scc_members_share_the_component_cost() {
    // Three-node cycle, exit reachable only from the last member: every
    // member is charged the full component weight plus the exit.
    let graph = edges(&[&[1], &[2], &[0, 3], &[]]);
    assert_eq!(acyclic_chain_costs(&graph, &unit(4)), vec![4, 4, 4, 1]);
}

#[test]
fn cycle_feeding_into_cycle_accumulates_across_components() {
    // {0, 1} cyclic, 1 -> 2, {2, 3} cyclic.
    let graph = edges(&[&[1], &[0, 2], &[3], &[2]]);
    let costs = acyclic_chain_costs(&graph, &unit(4));
    // Inner cycle {2, 3} costs 2; outer cycle pays its own 2 plus that.
    assert_eq!(costs, vec![4, 4, 2, 2]);
}

#[test]
fn dag_edges_between_sccs_accumulate_exactly() {
    // {0, 1} -> {2, 3} -> leaf 4, all edges cross-component.
    let graph = edges(&[&[1], &[0, 2], &[3], &[2, 4], &[]]);
    let costs = acyclic_chain_costs(&graph, &unit(5));
    assert_eq!(costs[4], 1);
    assert_eq!(costs[2], 3);
    assert_eq!(costs[3], 3);
    assert_eq!(costs[0], 5);
    assert_eq!(costs[1], 5);
}

#[test]
fn scc_exit_edges_take_maximum_over_member_exits() {
    // {0, 1} cyclic; 0 exits to the shallow leaf 2, 1 exits to the deep
    // chain 3 -> 4: the component cost follows the deeper exit.
    let graph = edges(&[&[1, 2], &[0, 3], &[], &[4], &[]]);
    let costs = acyclic_chain_costs(&graph, &unit(5));
    // Component weight 2 plus deep chain cost 2 beats shallow leaf cost 1.
    assert_eq!(costs[0], 4);
    assert_eq!(costs[1], 4);
    assert_eq!(costs[2], 1);
    assert_eq!(costs[3], 2);
    assert_eq!(costs[4], 1);
}

#[test]
fn nonuniform_scc_root_weights_accumulate() {
    let graph = edges(&[&[1], &[0, 2], &[]]);
    assert_eq!(acyclic_chain_costs(&graph, &[32, 32, 1]), vec![65, 65, 1]);
}

#[test]
fn component_weight_addition_saturates() {
    let graph = edges(&[&[1], &[0]]);
    assert_eq!(
        acyclic_chain_costs(&graph, &[usize::MAX, 1]),
        vec![usize::MAX, usize::MAX]
    );
}

#[test]
fn exit_cost_addition_saturates() {
    // 0 -> 1 where both weights are near the limit.
    let graph = edges(&[&[1], &[]]);
    assert_eq!(
        acyclic_chain_costs(&graph, &[usize::MAX, usize::MAX]),
        vec![usize::MAX, usize::MAX]
    );
}

#[test]
fn out_of_range_successors_are_skipped() {
    // Every successor index is invalid; the nodes cost their own weights.
    let graph = edges(&[&[7, usize::MAX], &[2, 100]]);
    assert_eq!(acyclic_chain_costs(&graph, &[5, 9]), vec![5, 9]);
}

#[test]
fn out_of_range_successors_do_not_break_cycles() {
    // {0, 1} mutually recursive, with dangling indices mixed in.
    let graph = edges(&[&[1, 9], &[0, usize::MAX]]);
    assert_eq!(acyclic_chain_costs(&graph, &unit(2)), vec![2, 2]);
}

#[test]
fn out_of_range_successors_alongside_valid_edges() {
    // 0 -> 1 (valid) and 0 -> 5 (dangling): only the valid edge counts.
    let graph = edges(&[&[1, 5], &[]]);
    assert_eq!(acyclic_chain_costs(&graph, &unit(2)), vec![2, 1]);
}

#[test]
fn duplicate_edges_do_not_double_count() {
    // 0 -> 1 twice; max over identical callees is idempotent.
    let graph = edges(&[&[1, 1], &[]]);
    assert_eq!(acyclic_chain_costs(&graph, &unit(2)), vec![2, 1]);
}

#[test]
fn disconnected_components_cost_independently() {
    // Chain 0 -> 1 plus a separate mutual recursion {2, 3}.
    let graph = edges(&[&[1], &[], &[3], &[2]]);
    assert_eq!(acyclic_chain_costs(&graph, &unit(4)), vec![2, 1, 2, 2]);
}

#[test]
fn caller_into_cycle_keeps_own_frame_plus_component() {
    // Acyclic chain 0 -> 1 feeding the mutual recursion {2, 3}.
    let graph = edges(&[&[1], &[2], &[3], &[2]]);
    assert_eq!(acyclic_chain_costs(&graph, &unit(4)), vec![4, 3, 2, 2]);
}

#[test]
fn layered_scc_chain_scales_linearly() {
    // 40 layers, each a three-node cycle, each layer's last node calling the
    // next layer's first node: cost at layer i is 3 * (40 - i).
    let layers = 40usize;
    let n = layers * 3;
    let mut lists: Vec<Vec<usize>> = Vec::with_capacity(n);
    for layer in 0..layers {
        let base = layer * 3;
        lists.push(vec![base + 1]);
        lists.push(vec![base + 2]);
        let mut last = vec![base];
        if layer + 1 < layers {
            last.push(base + 3);
        }
        lists.push(last);
    }
    let costs = acyclic_chain_costs(&lists, &unit(n));
    assert_eq!(costs.len(), n);
    for layer in 0..layers {
        let expected = 3 * (layers - layer);
        for member in 0..3 {
            assert_eq!(costs[layer * 3 + member], expected);
        }
    }
}

#[test]
fn wide_branching_dag_picks_deepest_path() {
    // Node 0 fans out to 64 independent chains of lengths 1..=64: the cost
    // must match the longest chain exactly.
    let width = 64usize;
    let total = 1 + width * (width + 1) / 2;
    let mut lists: Vec<Vec<usize>> = vec![Vec::new(); total];
    let mut cursor = 1usize;
    let mut roots = Vec::new();
    for length in 1..=width {
        roots.push(cursor);
        for link in 0..length {
            let node = cursor + link;
            if link + 1 < length {
                lists[node] = vec![node + 1];
            }
        }
        cursor += length;
    }
    lists[0] = roots;
    let costs = acyclic_chain_costs(&lists, &unit(total));
    assert_eq!(costs.len(), total);
    assert_eq!(costs[0], width + 1);
    for &cost in costs.iter().take(total).skip(1) {
        assert!(cost <= width);
    }
}
