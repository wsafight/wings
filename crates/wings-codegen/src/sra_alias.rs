use wings_ir::{Function, Operation};

fn uf_find(parent: &mut [usize], mut x: usize) -> usize {
    while parent[x] != x {
        parent[x] = parent[parent[x]];
        x = parent[x];
    }
    x
}

fn uf_union(parent: &mut [usize], a: usize, b: usize) {
    let ra = uf_find(parent, a);
    let rb = uf_find(parent, b);
    if ra != rb {
        parent[ra.max(rb)] = ra.min(rb);
    }
}

fn union_slice(
    parent: &mut [usize],
    forwarded: &[Option<usize>],
    base: usize,
    values: &[usize],
    limit: usize,
) {
    let len = parent.len();
    for (slot, &input) in values.iter().enumerate().take(limit) {
        if base + slot < len && input < len {
            uf_union(parent, base + slot, resolve(forwarded, input));
        }
    }
}

/// Builds phi-copy alias classes: registers linked by merge copies may hold
/// the same heap object at runtime. `Loop`/`While`/`EndLoop` inputs and loop-exit
/// phis `endloop..endloop + arity` merge into the loop-header phi registers
/// `header..header + arity`; `Else`/`EndIf` inputs merge into
/// `endif..endif + arity`. Loop-exit registers must be merged because on zero
/// iterations (or unmodified iterations) the exit handle aliases the pre-loop
/// initial value, which may still be live after the loop.
pub(crate) fn compute_alias_classes(
    function: &Function,
    forwarded: &[Option<usize>],
) -> Vec<usize> {
    let len = function.instructions.len();
    let mut parent: Vec<usize> = (0..len).collect();
    enum Region {
        Loop {
            header: usize,
            arity: usize,
            exit_values: Option<Vec<usize>>,
        },
        Branch {
            else_values: Option<Vec<usize>>,
        },
    }
    let mut regions: Vec<Region> = Vec::new();
    for (index, instruction) in function.instructions.iter().enumerate() {
        match instruction.operation {
            Operation::Loop(ref initials) => {
                let arity = initials.len();
                union_slice(&mut parent, forwarded, index, initials, arity);
                regions.push(Region::Loop {
                    header: index,
                    arity,
                    exit_values: None,
                });
            }
            Operation::While(_, ref values) => {
                if let Some(Region::Loop { exit_values, .. }) = regions.last_mut() {
                    *exit_values = Some(values.clone());
                }
            }
            Operation::EndLoop(ref values) => {
                if let Some(Region::Loop {
                    header,
                    arity,
                    exit_values,
                }) = regions.pop()
                {
                    union_slice(&mut parent, forwarded, header, values, arity);
                    for slot in 0..arity.min(values.len()) {
                        if index + slot < len && header + slot < len {
                            uf_union(&mut parent, index + slot, header + slot);
                        }
                    }
                    if let Some(exit_values) = exit_values {
                        union_slice(&mut parent, forwarded, index, &exit_values, arity);
                    }
                }
            }
            Operation::If(_) => regions.push(Region::Branch { else_values: None }),
            Operation::Else(ref values) => {
                if let Some(Region::Branch { else_values }) = regions.last_mut() {
                    *else_values = Some(values.clone());
                }
            }
            Operation::EndIf(ref values) => {
                if let Some(Region::Branch { else_values }) = regions.pop() {
                    union_slice(&mut parent, forwarded, index, values, values.len());
                    if let Some(else_values) = else_values {
                        union_slice(&mut parent, forwarded, index, &else_values, values.len());
                    }
                }
            }
            _ => {}
        }
    }
    for index in 0..len {
        uf_find(&mut parent, index);
    }
    parent
}

pub(crate) fn resolve(forwarded: &[Option<usize>], mut reg: usize) -> usize {
    while let Some(next) = forwarded[reg] {
        reg = next;
    }
    reg
}
