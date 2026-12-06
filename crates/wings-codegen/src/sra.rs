use wings_ir::{Function, Operation, RootPlan, operands};

/// Intraprocedural record forwarding and non-escaping record scalar replacement.
///
/// Because all business values in Wings are immutable and IR registers are in
/// topological SSA order:
/// 1. Any `RecordField { value, field }` whose source resolves to a `RecordNew`
///    in the same function can be forwarded directly to `arguments[field]` with
///    no heap call.
/// 2. Any `RecordNew` that has at least one forwarded `RecordField` consumer
///    and never escapes (not returned as state/reply and not consumed by any
///    non-forwarded operation) can be elided completely without allocating a
///    heap slot.
pub(crate) struct RecordAnalysis {
    pub(crate) forwarded: Vec<Option<usize>>,
    pub(crate) elided: Vec<bool>,
    /// Fully compressed union-find representative per register, merging every
    /// phi-merge copy edge (`Loop`/`EndLoop` and `Else`/`EndIf` merge inputs
    /// with their result registers). Two registers in the same class may hold
    /// the same heap object at runtime even when they are distinct SSA names,
    /// so in-place mutation or donor reuse of one is only sound when no other
    /// class member remains observable.
    alias: Vec<usize>,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum HeapReadKey {
    RecordField(usize, usize),
    HeadInt(usize),
    TailInts(usize),
    BytesLen(usize),
    StringLen(usize),
    IsEmptyInts(usize),
    ByteAt(usize, usize),
    ReadI64Be(usize, usize),
}

impl RecordAnalysis {
    pub(crate) fn analyze(function: &Function) -> Self {
        let len = function.instructions.len();
        let mut forwarded = vec![None; len];
        let mut forwarded_use = vec![false; len];
        let mut seen_reads: std::collections::HashMap<HeapReadKey, usize> =
            std::collections::HashMap::new();
        let mut seen_undo: Vec<HeapReadKey> = Vec::new();
        let mut scope_marks: Vec<usize> = Vec::new();

        for (index, instruction) in function.instructions.iter().enumerate() {
            match instruction.operation {
                Operation::If(_) | Operation::Loop(_) => {
                    scope_marks.push(seen_undo.len());
                }
                Operation::Else(_) => {
                    if let Some(&mark) = scope_marks.last() {
                        while seen_undo.len() > mark {
                            if let Some(key) = seen_undo.pop() {
                                seen_reads.remove(&key);
                            }
                        }
                    }
                }
                Operation::EndIf(_) | Operation::EndLoop(_) => {
                    if let Some(mark) = scope_marks.pop() {
                        while seen_undo.len() > mark {
                            if let Some(key) = seen_undo.pop() {
                                seen_reads.remove(&key);
                            }
                        }
                    }
                }
                Operation::RecordField { value, field } => {
                    let src = resolve(&forwarded, value);
                    if let Operation::RecordNew { ref arguments, .. } =
                        function.instructions[src].operation
                    {
                        if let Some(&arg) = arguments.get(field) {
                            forwarded[index] = Some(resolve(&forwarded, arg));
                            forwarded_use[src] = true;
                            continue;
                        }
                    }
                    let key = HeapReadKey::RecordField(src, field);
                    if let Some(&prev) = seen_reads.get(&key) {
                        forwarded[index] = Some(prev);
                    } else {
                        seen_reads.insert(key, index);
                        seen_undo.push(key);
                    }
                }
                Operation::HeadInt(value) => {
                    let src = resolve(&forwarded, value);
                    if let Operation::PrependInt(head, _) = function.instructions[src].operation {
                        forwarded[index] = Some(resolve(&forwarded, head));
                        forwarded_use[src] = true;
                        continue;
                    }
                    let key = HeapReadKey::HeadInt(src);
                    if let Some(&prev) = seen_reads.get(&key) {
                        forwarded[index] = Some(prev);
                    } else {
                        seen_reads.insert(key, index);
                        seen_undo.push(key);
                    }
                }
                Operation::TailInts(value) => {
                    let src = resolve(&forwarded, value);
                    if let Operation::PrependInt(_, tail) = function.instructions[src].operation {
                        forwarded[index] = Some(resolve(&forwarded, tail));
                        forwarded_use[src] = true;
                        continue;
                    }
                    let key = HeapReadKey::TailInts(src);
                    if let Some(&prev) = seen_reads.get(&key) {
                        forwarded[index] = Some(prev);
                    } else {
                        seen_reads.insert(key, index);
                        seen_undo.push(key);
                    }
                }
                Operation::BytesLen(value) => {
                    let key = HeapReadKey::BytesLen(resolve(&forwarded, value));
                    if let Some(&prev) = seen_reads.get(&key) {
                        forwarded[index] = Some(prev);
                    } else {
                        seen_reads.insert(key, index);
                        seen_undo.push(key);
                    }
                }
                Operation::StringLen(value) => {
                    let key = HeapReadKey::StringLen(resolve(&forwarded, value));
                    if let Some(&prev) = seen_reads.get(&key) {
                        forwarded[index] = Some(prev);
                    } else {
                        seen_reads.insert(key, index);
                        seen_undo.push(key);
                    }
                }
                Operation::IsEmptyInts(value) => {
                    let key = HeapReadKey::IsEmptyInts(resolve(&forwarded, value));
                    if let Some(&prev) = seen_reads.get(&key) {
                        forwarded[index] = Some(prev);
                    } else {
                        seen_reads.insert(key, index);
                        seen_undo.push(key);
                    }
                }
                Operation::ByteAt(value, offset) => {
                    let key = HeapReadKey::ByteAt(
                        resolve(&forwarded, value),
                        resolve(&forwarded, offset),
                    );
                    if let Some(&prev) = seen_reads.get(&key) {
                        forwarded[index] = Some(prev);
                    } else {
                        seen_reads.insert(key, index);
                        seen_undo.push(key);
                    }
                }
                Operation::ReadI64Be(value, offset) => {
                    let key = HeapReadKey::ReadI64Be(
                        resolve(&forwarded, value),
                        resolve(&forwarded, offset),
                    );
                    if let Some(&prev) = seen_reads.get(&key) {
                        forwarded[index] = Some(prev);
                    } else {
                        seen_reads.insert(key, index);
                        seen_undo.push(key);
                    }
                }
                _ => {}
            }
        }

        let mut escapes = vec![false; len];
        let mut elided = vec![false; len];
        if function.state < len {
            escapes[resolve(&forwarded, function.state)] = true;
        }
        if function.reply < len {
            escapes[resolve(&forwarded, function.reply)] = true;
        }

        for index in (0..len).rev() {
            if let Some(target) = forwarded[index] {
                if escapes[index] {
                    escapes[target] = true;
                }
                continue;
            }
            if matches!(
                function.instructions[index].operation,
                Operation::RecordNew { .. } | Operation::PrependInt(_, _)
            ) && !escapes[index]
                && forwarded_use[index]
            {
                elided[index] = true;
                continue;
            }
            for operand in operands(&function.instructions[index].operation) {
                escapes[resolve(&forwarded, operand)] = true;
            }
        }

        let alias = compute_alias_classes(function, &forwarded);

        Self {
            forwarded,
            elided,
            alias,
        }
    }

    /// Union-find representative of `register`'s phi-copy alias class,
    /// canonicalized through forwarding first.
    pub(crate) fn alias_class(&self, register: usize) -> usize {
        self.alias
            .get(resolve(&self.forwarded, register))
            .copied()
            .unwrap_or(register)
    }

    /// Returns `true` when `operand` may be mutated or reused in place at
    /// instruction `output`: no register in `operand`'s phi-copy alias class
    /// (including `operand` itself) is observable after the mutation.
    /// `live_after` is the reference liveness set at `output + 1`; `output`
    /// itself is exempt because it is the freshly produced handle (a
    /// generation-bumped reuse or a logically new value), never an observer of
    /// the pre-mutation object.
    pub(crate) fn inplace_safe(
        &self,
        operand: usize,
        output: usize,
        live_after: &[usize],
        state: usize,
        reply: usize,
    ) -> bool {
        let class = self.alias_class(operand);
        // Only registers defined before `output` (`r < output`) can already
        // hold a handle aliasing `operand` at `output`; `state`/`reply` defined
        // later (e.g. a post-loop exit phi while mutating inside the loop) do
        // not exist yet and cannot observe the pre-mutation value.
        live_after
            .iter()
            .copied()
            .chain([state, reply].into_iter().filter(|&r| r < output))
            .all(|member| member == output || self.alias_class(member) != class)
    }

    /// Rewrites a `RootPlan` with the default `MAX_SHADOW_ROOTS` cap.
    #[cfg(test)]
    pub(crate) fn rewrite_root_plan(&mut self, function: &Function, plan: &mut RootPlan) {
        self.rewrite_root_plan_bounded(function, plan, wings_abi::MAX_SHADOW_ROOTS);
    }

    /// Computes and rewrites a `RootPlan` for a compiled body: procedures and
    /// functions that call other procedures preserve their pre-SRA root
    /// capacity so aggregate call-chain budgets stay within `MAX_SHADOW_ROOTS`.
    pub(crate) fn plan_for_body(&mut self, function: &Function, is_procedure: bool) -> RootPlan {
        let mut plan = function.root_plan();
        let preserves_chain = is_procedure
            || function
                .instructions
                .iter()
                .any(|inst| matches!(inst.operation, Operation::Call { .. }));
        let limit = if preserves_chain {
            plan.capacity
        } else {
            wings_abi::MAX_SHADOW_ROOTS
        };
        self.rewrite_root_plan_bounded(function, &mut plan, limit);
        plan
    }

    /// Rewrites a `RootPlan` so elided `RecordNew` registers are never
    /// published into `ShadowFrame`, while any reference-typed fields they
    /// captured remain rooted across safepoints. If expanding an elided record
    /// would push any safepoint past `max_roots`, elision for that record is
    /// retracted so the shadow-root budget is never exceeded.
    pub(crate) fn rewrite_root_plan_bounded(
        &mut self,
        function: &Function,
        plan: &mut RootPlan,
        max_roots: usize,
    ) {
        if !self.elided.iter().any(|&flag| flag) && !self.forwarded.iter().any(Option::is_some) {
            return;
        }
        let max_roots = max_roots
            .max(plan.capacity)
            .min(wings_abi::MAX_SHADOW_ROOTS);
        let original = plan.at.clone();
        loop {
            let mut next_at = Vec::with_capacity(original.len());
            let mut capacity = 0usize;
            let mut retracted = false;
            for live in &original {
                if live
                    .iter()
                    .all(|&reg| !self.elided[reg] && self.forwarded[reg].is_none())
                {
                    capacity = capacity.max(live.len());
                    next_at.push(live.clone());
                    continue;
                }
                let mut expanded = Vec::with_capacity(live.len());
                for &reg in live {
                    self.expand_root(function, reg, &mut expanded);
                }
                expanded.sort_unstable();
                expanded.dedup();
                if expanded.len() > max_roots {
                    for &reg in live {
                        let resolved = resolve(&self.forwarded, reg);
                        if self.elided[resolved] {
                            self.retract_elided(function, resolved);
                            retracted = true;
                            break;
                        }
                    }
                    if retracted {
                        break;
                    }
                }
                capacity = capacity.max(expanded.len());
                next_at.push(expanded);
            }
            if !retracted {
                plan.at = next_at;
                plan.capacity = capacity;
                return;
            }
        }
    }

    fn retract_elided(&mut self, function: &Function, reg: usize) {
        let resolved = resolve(&self.forwarded, reg);
        if !self.elided[resolved] {
            return;
        }
        self.elided[resolved] = false;
        match function.instructions[resolved].operation {
            Operation::RecordNew { ref arguments, .. } => {
                for &arg in arguments {
                    self.retract_elided(function, arg);
                }
            }
            Operation::PrependInt(_, tail) => {
                self.retract_elided(function, tail);
            }
            _ => {}
        }
    }

    fn expand_root(&self, function: &Function, reg: usize, out: &mut Vec<usize>) {
        let resolved = resolve(&self.forwarded, reg);
        if self.elided[resolved] {
            match function.instructions[resolved].operation {
                Operation::RecordNew { ref arguments, .. } => {
                    for &arg in arguments {
                        if function.instructions[arg].ty.is_reference() {
                            self.expand_root(function, arg, out);
                        }
                    }
                }
                Operation::PrependInt(_, tail) if function.instructions[tail].ty.is_reference() => {
                    self.expand_root(function, tail, out);
                }
                _ => {}
            }
        } else if function.instructions[resolved].ty.is_reference() {
            out.push(resolved);
        }
    }

    pub(crate) fn is_no_op_heap(&self, index: usize) -> bool {
        self.elided[index] || self.forwarded[index].is_some()
    }

    /// Computes Perceus slot-reuse donor registers for inline `RecordNew` and
    /// `PrependInt` allocations. A dead inline-slot register `donor` consumed
    /// earlier in the same basic block is paired with `alloc_idx` only when no
    /// register in `donor`'s phi-copy alias class remains observable after the
    /// allocation: reusing the slot bumps its generation, so any aliasing
    /// handle that outlives the reuse would turn into a stale-generation
    /// reference. Aliases created by heap extraction (record fields, list
    /// tails) or managed calls need no compile-time proof because those
    /// channels pin `Slot::unique` at runtime and `emit_reuse_or_alloc`
    /// dynamically refuses pinned donors.
    pub(crate) fn compute_reuse_donors(
        &self,
        function: &Function,
        plan: &RootPlan,
    ) -> Vec<Option<usize>> {
        let len = function.instructions.len();
        let mut donors = vec![None; len];
        let mut recent_dead: Option<usize> = None;

        for (index, donor_slot) in donors.iter_mut().enumerate() {
            let op = &function.instructions[index].operation;
            if matches!(
                op,
                Operation::Loop(_)
                    | Operation::While(_)
                    | Operation::EndLoop(_)
                    | Operation::If(_)
                    | Operation::Else(_)
                    | Operation::EndIf(_)
                    | Operation::PhiValue(_)
                    | Operation::Call { .. }
            ) {
                recent_dead = None;
                continue;
            }

            // Death-read detection runs before the no-op skip: CSE/SRA
            // forwarding replaces the *load*, not the consumption, so a
            // forwarded read is still the exact point where its source
            // register dies and becomes a reuse donor.
            if let Operation::RecordField { value, .. }
            | Operation::HeadInt(value)
            | Operation::TailInts(value)
            | Operation::IsEmptyInts(value) = *op
            {
                let cand = resolve(&self.forwarded, value);
                if matches!(
                    function.instructions[cand].ty,
                    wings_abi::ValueType::RecordRef(_) | wings_abi::ValueType::ListRef
                ) && !self.elided[cand]
                    && plan.at[index + 1].binary_search(&cand).is_err()
                    && function.state != cand
                    && function.reply != cand
                {
                    recent_dead = Some(cand);
                }
            }

            if self.is_no_op_heap(index) {
                continue;
            }

            let is_inline_target = match op {
                Operation::RecordNew { arguments, .. } => {
                    arguments.len() <= wings_abi::HEAP_SLOT_INLINE_FIELDS
                        && arguments.iter().all(|&reg| {
                            function.instructions[reg].ty != wings_abi::ValueType::RequestId
                        })
                }
                Operation::PrependInt(_, _) => true,
                _ => false,
            };
            if is_inline_target {
                if let Some(donor) = recent_dead {
                    let donor_class = self.alias_class(donor);
                    let dead_now = plan.at[index].binary_search(&donor).is_err()
                        && plan.at[index + 1].binary_search(&donor).is_err()
                        && function.state != donor
                        && function.reply != donor
                        && !operands(op).any(|arg| {
                            let resolved = resolve(&self.forwarded, arg);
                            resolved == donor || self.alias_class(resolved) == donor_class
                        });
                    if dead_now
                        && self.inplace_safe(
                            donor,
                            index,
                            &plan.at[index + 1],
                            function.state,
                            function.reply,
                        )
                    {
                        *donor_slot = Some(donor);
                        recent_dead = None;
                    }
                }
            } else if matches!(
                op,
                Operation::Collect
                    | Operation::RecordNew { .. }
                    | Operation::BytesLiteral(_)
                    | Operation::StringLiteral(_)
                    | Operation::FillBytes(_, _)
                    | Operation::ReplaceByte(_)
                    | Operation::ReplaceI64Be(_)
                    | Operation::StringFromBytes(_)
                    | Operation::StringBytes(_)
                    | Operation::StringSlice(_)
                    | Operation::ConcatStrings(_, _)
                    | Operation::FormatString { .. }
                    | Operation::IntToString(_)
                    | Operation::BoolToString(_)
                    | Operation::SendActor { .. }
                    | Operation::SendAfterActor { .. }
                    | Operation::RequestActor { .. }
                    | Operation::SpawnActor { .. }
                    | Operation::Monitor { .. }
                    | Operation::Hostcall { .. }
            ) {
                // Any intervening runtime allocation, GC, or effect may reclaim
                // the dead donor slot before the next inline allocation.
                recent_dead = None;
            }
        }
        donors
    }
}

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

/// Builds phi-copy alias classes: registers linked by merge copies may hold
/// the same heap object at runtime. `Loop`/`EndLoop` inputs and loop-exit phis
/// `endloop..endloop + arity` merge into the loop-header phi registers
/// `header..header + arity`; `Else`/`EndIf` inputs merge into
/// `endif..endif + arity`. Loop-exit registers must be merged because on zero
/// iterations (or unmodified iterations) the exit handle aliases the pre-loop
/// initial value, which may still be live after the loop.
fn compute_alias_classes(function: &Function, forwarded: &[Option<usize>]) -> Vec<usize> {
    let len = function.instructions.len();
    let mut parent: Vec<usize> = (0..len).collect();
    enum Region {
        Loop { header: usize, arity: usize },
        Branch { else_values: Option<Vec<usize>> },
    }
    let mut regions: Vec<Region> = Vec::new();
    for (index, instruction) in function.instructions.iter().enumerate() {
        match instruction.operation {
            Operation::Loop(ref initials) => {
                let arity = initials.len();
                for (slot, &input) in initials.iter().enumerate() {
                    if index + slot < len && input < len {
                        uf_union(&mut parent, index + slot, resolve(forwarded, input));
                    }
                }
                regions.push(Region::Loop {
                    header: index,
                    arity,
                });
            }
            Operation::EndLoop(ref values) => {
                if let Some(Region::Loop { header, arity }) = regions.pop() {
                    for (slot, &input) in values.iter().enumerate().take(arity) {
                        if header + slot < len && input < len {
                            uf_union(&mut parent, header + slot, resolve(forwarded, input));
                        }
                        if index + slot < len && header + slot < len {
                            uf_union(&mut parent, index + slot, header + slot);
                        }
                    }
                }
            }
            Operation::If(_) => {
                regions.push(Region::Branch { else_values: None });
            }
            Operation::Else(ref values) => {
                if let Some(Region::Branch { else_values }) = regions.last_mut() {
                    *else_values = Some(values.clone());
                }
            }
            Operation::EndIf(ref values) => {
                if let Some(Region::Branch { else_values }) = regions.pop() {
                    for (slot, &input) in values.iter().enumerate() {
                        if index + slot < len && input < len {
                            uf_union(&mut parent, index + slot, resolve(forwarded, input));
                        }
                    }
                    if let Some(else_values) = else_values {
                        for (slot, &input) in else_values.iter().enumerate().take(values.len()) {
                            if index + slot < len && input < len {
                                uf_union(&mut parent, index + slot, resolve(forwarded, input));
                            }
                        }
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

fn resolve(forwarded: &[Option<usize>], mut reg: usize) -> usize {
    while let Some(next) = forwarded[reg] {
        reg = next;
    }
    reg
}

#[cfg(test)]
mod tests {
    use wings_abi::ValueType;
    use wings_ir::{Function, Instruction, Operation, Operator};

    use super::RecordAnalysis;

    #[test]
    fn elides_non_escaping_scalar_record_and_clears_root_plan() {
        let function = Function {
            instructions: vec![
                Instruction {
                    ty: ValueType::Int,
                    operation: Operation::Constant(10),
                },
                Instruction {
                    ty: ValueType::Int,
                    operation: Operation::Constant(32),
                },
                Instruction {
                    ty: ValueType::RecordRef(0),
                    operation: Operation::RecordNew {
                        schema: 0,
                        arguments: vec![0, 1],
                    },
                },
                Instruction {
                    ty: ValueType::Int,
                    operation: Operation::RecordField { value: 2, field: 0 },
                },
                Instruction {
                    ty: ValueType::Int,
                    operation: Operation::RecordField { value: 2, field: 1 },
                },
                Instruction {
                    ty: ValueType::Int,
                    operation: Operation::Binary(Operator::Add, 3, 4),
                },
            ],
            state: 5,
            reply: 5,
        };
        let mut analysis = RecordAnalysis::analyze(&function);
        assert!(analysis.elided[2]);
        assert_eq!(analysis.forwarded[3], Some(0));
        assert_eq!(analysis.forwarded[4], Some(1));

        let mut plan = function.root_plan();
        assert!(plan.capacity >= 1);
        analysis.rewrite_root_plan(&function, &mut plan);
        assert_eq!(plan.capacity, 0);
    }

    #[test]
    fn escaping_record_keeps_allocation_but_forwards_field_reads() {
        let function = Function {
            instructions: vec![
                Instruction {
                    ty: ValueType::Int,
                    operation: Operation::Constant(7),
                },
                Instruction {
                    ty: ValueType::RecordRef(0),
                    operation: Operation::RecordNew {
                        schema: 0,
                        arguments: vec![0],
                    },
                },
                Instruction {
                    ty: ValueType::Int,
                    operation: Operation::RecordField { value: 1, field: 0 },
                },
            ],
            state: 1,
            reply: 2,
        };
        let analysis = RecordAnalysis::analyze(&function);
        assert!(!analysis.elided[1]);
        assert_eq!(analysis.forwarded[2], Some(0));
    }

    #[test]
    fn elided_record_keeps_captured_reference_fields_rooted() {
        let function = Function {
            instructions: vec![
                Instruction {
                    ty: ValueType::StringRef,
                    operation: Operation::StringLiteral("hi".into()),
                },
                Instruction {
                    ty: ValueType::RecordRef(0),
                    operation: Operation::RecordNew {
                        schema: 0,
                        arguments: vec![0],
                    },
                },
                Instruction {
                    ty: ValueType::Int,
                    operation: Operation::Collect,
                },
                Instruction {
                    ty: ValueType::StringRef,
                    operation: Operation::RecordField { value: 1, field: 0 },
                },
            ],
            state: 3,
            reply: 2,
        };
        let mut analysis = RecordAnalysis::analyze(&function);
        assert!(analysis.elided[1]);
        assert_eq!(analysis.forwarded[3], Some(0));

        let mut plan = function.root_plan();
        analysis.rewrite_root_plan(&function, &mut plan);
        assert!(plan.at[2].contains(&0));
        assert!(!plan.at[2].contains(&1));
    }

    #[test]
    fn unused_record_new_is_not_elided() {
        let function = Function {
            instructions: vec![
                Instruction {
                    ty: ValueType::Int,
                    operation: Operation::Constant(1),
                },
                Instruction {
                    ty: ValueType::RecordRef(0),
                    operation: Operation::RecordNew {
                        schema: 0,
                        arguments: vec![0],
                    },
                },
            ],
            state: 0,
            reply: 0,
        };
        let analysis = RecordAnalysis::analyze(&function);
        assert!(!analysis.elided[1]);
    }

    #[test]
    fn cse_forwards_dominating_immutable_heap_reads_respecting_branch_scopes() {
        let function = Function {
            instructions: vec![
                Instruction {
                    ty: ValueType::RecordRef(0),
                    operation: Operation::State,
                },
                Instruction {
                    ty: ValueType::Int,
                    operation: Operation::RecordField { value: 0, field: 0 },
                },
                Instruction {
                    ty: ValueType::Int,
                    operation: Operation::RecordField { value: 0, field: 0 },
                },
                Instruction {
                    ty: ValueType::Bool,
                    operation: Operation::Constant(1),
                },
                Instruction {
                    ty: ValueType::Unit,
                    operation: Operation::If(3),
                },
                // Dominated by outer read at reg 1 -> forwarded to 1.
                Instruction {
                    ty: ValueType::Int,
                    operation: Operation::RecordField { value: 0, field: 0 },
                },
                // First read of field 1 inside `then` branch.
                Instruction {
                    ty: ValueType::Int,
                    operation: Operation::RecordField { value: 0, field: 1 },
                },
                Instruction {
                    ty: ValueType::Unit,
                    operation: Operation::Else(vec![5]),
                },
                // `then`-branch read of field 1 does NOT dominate `else` -> NOT forwarded.
                Instruction {
                    ty: ValueType::Int,
                    operation: Operation::RecordField { value: 0, field: 1 },
                },
                Instruction {
                    ty: ValueType::Unit,
                    operation: Operation::EndIf(vec![8]),
                },
                // Neither branch dominates after EndIf -> field 1 is NOT forwarded.
                Instruction {
                    ty: ValueType::Int,
                    operation: Operation::RecordField { value: 0, field: 1 },
                },
                // Outer read of field 0 STILL dominates after EndIf -> forwarded to 1.
                Instruction {
                    ty: ValueType::Int,
                    operation: Operation::RecordField { value: 0, field: 0 },
                },
            ],
            state: 0,
            reply: 11,
        };
        let analysis = RecordAnalysis::analyze(&function);
        assert_eq!(analysis.forwarded[1], None);
        assert_eq!(analysis.forwarded[2], Some(1));
        assert_eq!(analysis.forwarded[5], Some(1));
        assert_eq!(analysis.forwarded[6], None);
        assert_eq!(analysis.forwarded[8], None);
        assert_eq!(analysis.forwarded[10], None);
        assert_eq!(analysis.forwarded[11], Some(1));
    }

    fn inst(ty: ValueType, operation: Operation) -> Instruction {
        Instruction { ty, operation }
    }

    #[test]
    fn bytes_and_string_length_reads_are_deduplicated_in_straight_line_code() {
        let function = Function {
            instructions: vec![
                inst(ValueType::BytesRef, Operation::Argument(0)),
                inst(ValueType::Int, Operation::BytesLen(0)),
                inst(ValueType::Int, Operation::BytesLen(0)),
                inst(ValueType::StringRef, Operation::StringLiteral("x".into())),
                inst(ValueType::Int, Operation::StringLen(3)),
                inst(ValueType::Int, Operation::StringLen(3)),
            ],
            state: 1,
            reply: 5,
        };
        let analysis = RecordAnalysis::analyze(&function);
        assert_eq!(analysis.forwarded[1], None);
        assert_eq!(analysis.forwarded[2], Some(1));
        assert_eq!(analysis.forwarded[4], None);
        assert_eq!(analysis.forwarded[5], Some(4));
    }

    #[test]
    fn is_empty_ints_reads_are_deduplicated() {
        let function = Function {
            instructions: vec![
                inst(ValueType::ListRef, Operation::EmptyInts),
                inst(ValueType::Bool, Operation::IsEmptyInts(0)),
                inst(ValueType::Bool, Operation::IsEmptyInts(0)),
            ],
            state: 2,
            reply: 2,
        };
        let analysis = RecordAnalysis::analyze(&function);
        assert_eq!(analysis.forwarded[1], None);
        assert_eq!(analysis.forwarded[2], Some(1));
    }

    #[test]
    fn distinct_fields_of_the_same_record_are_tracked_independently() {
        let function = Function {
            instructions: vec![
                inst(ValueType::RecordRef(0), Operation::Argument(0)),
                inst(
                    ValueType::Int,
                    Operation::RecordField { value: 0, field: 0 },
                ),
                inst(
                    ValueType::Int,
                    Operation::RecordField { value: 0, field: 1 },
                ),
                inst(
                    ValueType::Int,
                    Operation::RecordField { value: 0, field: 0 },
                ),
                inst(
                    ValueType::Int,
                    Operation::RecordField { value: 0, field: 1 },
                ),
            ],
            state: 4,
            reply: 4,
        };
        let analysis = RecordAnalysis::analyze(&function);
        assert_eq!(analysis.forwarded[1], None);
        assert_eq!(analysis.forwarded[2], None);
        assert_eq!(analysis.forwarded[3], Some(1));
        assert_eq!(analysis.forwarded[4], Some(2));
    }

    #[test]
    fn nested_record_field_reads_forward_transitively_through_chains() {
        // inner = RecordNew [10]; outer = RecordNew [inner]; both reads collapse
        // straight to the original constant register.
        let function = Function {
            instructions: vec![
                inst(ValueType::Int, Operation::Constant(10)),
                inst(
                    ValueType::RecordRef(0),
                    Operation::RecordNew {
                        schema: 0,
                        arguments: vec![0],
                    },
                ),
                inst(
                    ValueType::RecordRef(1),
                    Operation::RecordNew {
                        schema: 1,
                        arguments: vec![1],
                    },
                ),
                inst(
                    ValueType::RecordRef(0),
                    Operation::RecordField { value: 2, field: 0 },
                ),
                inst(
                    ValueType::Int,
                    Operation::RecordField { value: 3, field: 0 },
                ),
            ],
            state: 4,
            reply: 4,
        };
        let analysis = RecordAnalysis::analyze(&function);
        assert_eq!(analysis.forwarded[3], Some(1));
        assert_eq!(analysis.forwarded[4], Some(0));
        assert!(analysis.elided[1]);
        assert!(analysis.elided[2]);
    }

    #[test]
    fn record_flowing_out_of_a_branch_escapes_and_is_not_elided() {
        // A record carried out of a conditional through EndIf merge values is
        // consumed by non-forwarded control-flow operands and must escape.
        let function = Function {
            instructions: vec![
                inst(ValueType::Int, Operation::Constant(1)),
                inst(
                    ValueType::RecordRef(0),
                    Operation::RecordNew {
                        schema: 0,
                        arguments: vec![0],
                    },
                ),
                inst(
                    ValueType::Int,
                    Operation::RecordField { value: 1, field: 0 },
                ),
                inst(ValueType::Bool, Operation::Constant(1)),
                inst(ValueType::Unit, Operation::If(3)),
                inst(ValueType::Unit, Operation::Else(vec![1])),
                inst(ValueType::RecordRef(0), Operation::EndIf(vec![1])),
            ],
            state: 2,
            reply: 6,
        };
        let analysis = RecordAnalysis::analyze(&function);
        assert!(!analysis.elided[1]);
    }

    #[test]
    fn record_consumed_as_value_escapes_and_is_not_elided() {
        let function = Function {
            instructions: vec![
                inst(ValueType::Int, Operation::Constant(1)),
                inst(
                    ValueType::RecordRef(0),
                    Operation::RecordNew {
                        schema: 0,
                        arguments: vec![0],
                    },
                ),
                inst(
                    ValueType::Int,
                    Operation::RecordField { value: 1, field: 0 },
                ),
                // Nested RecordNew captures the record by value -> escape.
                inst(
                    ValueType::RecordRef(1),
                    Operation::RecordNew {
                        schema: 1,
                        arguments: vec![1],
                    },
                ),
            ],
            state: 2,
            reply: 3,
        };
        let analysis = RecordAnalysis::analyze(&function);
        assert_eq!(analysis.forwarded[2], Some(0));
        assert!(!analysis.elided[1]);
    }

    #[test]
    fn cse_inside_loop_does_not_leak_but_pre_loop_reads_still_dominate() {
        let function = Function {
            instructions: vec![
                inst(ValueType::RecordRef(0), Operation::State),
                // Pre-loop read of field 0 dominates everything after.
                inst(
                    ValueType::Int,
                    Operation::RecordField { value: 0, field: 0 },
                ),
                inst(ValueType::Int, Operation::Constant(0)),
                inst(ValueType::Int, Operation::Loop(vec![2])),
                inst(ValueType::Bool, Operation::Constant(1)),
                inst(ValueType::Unit, Operation::While(4)),
                // First read of field 1 inside the loop.
                inst(
                    ValueType::Int,
                    Operation::RecordField { value: 0, field: 1 },
                ),
                // Dominated by the in-loop read above.
                inst(
                    ValueType::Int,
                    Operation::RecordField { value: 0, field: 1 },
                ),
                inst(ValueType::Int, Operation::EndLoop(vec![3])),
                // In-loop reads must not leak past EndLoop.
                inst(
                    ValueType::Int,
                    Operation::RecordField { value: 0, field: 1 },
                ),
                // The pre-loop read of field 0 still dominates after the loop.
                inst(
                    ValueType::Int,
                    Operation::RecordField { value: 0, field: 0 },
                ),
            ],
            state: 0,
            reply: 10,
        };
        let analysis = RecordAnalysis::analyze(&function);
        assert_eq!(analysis.forwarded[6], None);
        assert_eq!(analysis.forwarded[7], Some(6));
        assert_eq!(analysis.forwarded[9], None);
        assert_eq!(analysis.forwarded[10], Some(1));
    }

    #[test]
    fn record_field_read_after_else_is_not_forwarded_from_then_branch() {
        let function = Function {
            instructions: vec![
                inst(ValueType::RecordRef(0), Operation::State),
                inst(ValueType::Bool, Operation::Constant(1)),
                inst(ValueType::Unit, Operation::If(1)),
                inst(
                    ValueType::Int,
                    Operation::RecordField { value: 0, field: 0 },
                ),
                inst(ValueType::Unit, Operation::Else(vec![3])),
                inst(ValueType::Int, Operation::Constant(0)),
                inst(ValueType::Int, Operation::EndIf(vec![5])),
                // Neither branch dominates the merge: no forwarding.
                inst(
                    ValueType::Int,
                    Operation::RecordField { value: 0, field: 0 },
                ),
            ],
            state: 0,
            reply: 7,
        };
        let analysis = RecordAnalysis::analyze(&function);
        assert_eq!(analysis.forwarded[3], None);
        assert_eq!(analysis.forwarded[7], None);
    }

    #[test]
    fn reads_identical_in_both_branch_arms_still_do_not_forward_at_merge() {
        // Even when both arms read the same field, neither individual read
        // dominates the merge point, so no forwarding may occur.
        let function = Function {
            instructions: vec![
                inst(ValueType::RecordRef(0), Operation::State),
                inst(ValueType::Bool, Operation::Constant(1)),
                inst(ValueType::Unit, Operation::If(1)),
                inst(
                    ValueType::Int,
                    Operation::RecordField { value: 0, field: 0 },
                ),
                inst(ValueType::Unit, Operation::Else(vec![3])),
                inst(
                    ValueType::Int,
                    Operation::RecordField { value: 0, field: 0 },
                ),
                inst(ValueType::Int, Operation::EndIf(vec![5])),
                inst(
                    ValueType::Int,
                    Operation::RecordField { value: 0, field: 0 },
                ),
            ],
            state: 0,
            reply: 7,
        };
        let analysis = RecordAnalysis::analyze(&function);
        assert_eq!(analysis.forwarded[3], None);
        assert_eq!(analysis.forwarded[5], None);
        assert_eq!(analysis.forwarded[7], None);
    }

    #[test]
    fn rewrite_root_plan_is_a_no_op_without_forwarding_or_elision() {
        let function = Function {
            instructions: vec![
                inst(ValueType::ListRef, Operation::EmptyInts),
                inst(ValueType::Int, Operation::Constant(3)),
                inst(ValueType::ListRef, Operation::PrependInt(1, 0)),
            ],
            state: 2,
            reply: 2,
        };
        let mut analysis = RecordAnalysis::analyze(&function);
        assert!(analysis.forwarded.iter().all(Option::is_none));
        assert!(analysis.elided.iter().all(|&flag| !flag));
        let original = function.root_plan();
        let mut plan = function.root_plan();
        analysis.rewrite_root_plan(&function, &mut plan);
        assert_eq!(plan.capacity, original.capacity);
        assert_eq!(plan.at.len(), original.at.len());
        for (rewritten, expected) in plan.at.iter().zip(original.at.iter()) {
            assert_eq!(rewritten, expected);
        }
    }

    #[test]
    fn partially_forwarded_record_field_out_of_bounds_reads_heap() {
        // Field 1 is out of bounds for a single-field record: the analysis
        // must not forward it anywhere.
        let function = Function {
            instructions: vec![
                inst(ValueType::Int, Operation::Constant(1)),
                inst(
                    ValueType::RecordRef(0),
                    Operation::RecordNew {
                        schema: 0,
                        arguments: vec![0],
                    },
                ),
                inst(
                    ValueType::Int,
                    Operation::RecordField { value: 1, field: 0 },
                ),
                inst(
                    ValueType::Int,
                    Operation::RecordField { value: 1, field: 1 },
                ),
            ],
            state: 2,
            reply: 2,
        };
        let analysis = RecordAnalysis::analyze(&function);
        assert_eq!(analysis.forwarded[2], Some(0));
        assert_eq!(analysis.forwarded[3], None);
    }

    #[test]
    fn is_no_op_heap_marks_forwarded_reads_and_elided_allocations() {
        let function = Function {
            instructions: vec![
                inst(ValueType::Int, Operation::Constant(1)),
                inst(
                    ValueType::RecordRef(0),
                    Operation::RecordNew {
                        schema: 0,
                        arguments: vec![0],
                    },
                ),
                inst(
                    ValueType::Int,
                    Operation::RecordField { value: 1, field: 0 },
                ),
            ],
            state: 2,
            reply: 2,
        };
        let analysis = RecordAnalysis::analyze(&function);
        assert!(analysis.is_no_op_heap(1));
        assert!(analysis.is_no_op_heap(2));
        assert!(!analysis.is_no_op_heap(0));
    }

    #[test]
    fn record_replying_as_state_escapes_even_with_forwarded_reads() {
        let function = Function {
            instructions: vec![
                inst(ValueType::Int, Operation::Constant(1)),
                inst(
                    ValueType::RecordRef(0),
                    Operation::RecordNew {
                        schema: 0,
                        arguments: vec![0],
                    },
                ),
                inst(
                    ValueType::Int,
                    Operation::RecordField { value: 1, field: 0 },
                ),
            ],
            state: 1,
            reply: 2,
        };
        let analysis = RecordAnalysis::analyze(&function);
        assert!(!analysis.elided[1]);
        assert_eq!(analysis.forwarded[2], Some(0));
    }

    #[test]
    fn deduplicates_immutable_byte_at_and_read_i64_be_in_same_scope() {
        let function = Function {
            instructions: vec![
                inst(ValueType::BytesRef, Operation::State),
                inst(ValueType::Int, Operation::Constant(0)),
                inst(ValueType::Int, Operation::ByteAt(0, 1)),
                inst(ValueType::Int, Operation::ByteAt(0, 1)),
                inst(ValueType::Int, Operation::ReadI64Be(0, 1)),
                inst(ValueType::Int, Operation::ReadI64Be(0, 1)),
            ],
            state: 0,
            reply: 5,
        };
        let analysis = RecordAnalysis::analyze(&function);
        assert_eq!(analysis.forwarded[3], Some(2));
        assert_eq!(analysis.forwarded[5], Some(4));
        assert!(analysis.is_no_op_heap(3));
        assert!(analysis.is_no_op_heap(5));
    }

    #[test]
    fn perceus_reuse_selects_loop_carried_donor_and_rejects_aliased_branch_merge() {
        // Loop-carried Pair update: p_phi (reg 4) dies at RecordField(4, 1) (reg 7),
        // and RecordNew (reg 10) reuses reg 4 in place!
        let loop_fn = Function {
            instructions: vec![
                inst(ValueType::Int, Operation::Constant(0)),  // 0
                inst(ValueType::Int, Operation::Constant(10)), // 1
                inst(
                    ValueType::RecordRef(0),
                    Operation::RecordNew {
                        schema: 0,
                        arguments: vec![0, 0],
                    },
                ), // 2: init_p
                inst(ValueType::Int, Operation::Loop(vec![0, 2])), // 3: i_phi
                inst(ValueType::RecordRef(0), Operation::PhiValue(1)), // 4: p_phi
                inst(
                    ValueType::Bool,
                    Operation::Compare(wings_ir::Comparison::Less, 3, 1),
                ), // 5
                inst(ValueType::Unit, Operation::While(5)),    // 6
                inst(
                    ValueType::Int,
                    Operation::RecordField { value: 4, field: 0 },
                ), // 7
                inst(
                    ValueType::Int,
                    Operation::RecordField { value: 4, field: 1 },
                ), // 8 (p_phi dies here!)
                inst(ValueType::Int, Operation::Constant(1)),  // 9
                inst(ValueType::Int, Operation::Binary(Operator::Add, 7, 3)), // 10
                inst(ValueType::Int, Operation::Binary(Operator::Add, 8, 9)), // 11
                inst(
                    ValueType::RecordRef(0),
                    Operation::RecordNew {
                        schema: 0,
                        arguments: vec![10, 11],
                    },
                ), // 12: next_p -> reuses 4!
                inst(ValueType::Int, Operation::Binary(Operator::Add, 3, 9)), // 13
                inst(ValueType::Int, Operation::EndLoop(vec![13, 12])), // 14
                inst(ValueType::RecordRef(0), Operation::PhiValue(1)), // 15
            ],
            state: 0,
            reply: 15,
        };
        let mut analysis = RecordAnalysis::analyze(&loop_fn);
        let mut plan = loop_fn.root_plan();
        analysis.rewrite_root_plan(&loop_fn, &mut plan);
        let donors = analysis.compute_reuse_donors(&loop_fn, &plan);
        assert_eq!(donors[12], Some(4));

        // Aliased branch merge: `a` (reg 1) may equal `b` (reg 4) while `a` stays live
        // past `c = RecordNew` (reg 7) for `a.x` (reg 8) -> MUST NOT reuse `b`!
        let aliased_fn = Function {
            instructions: vec![
                inst(ValueType::Bool, Operation::Argument(0)), // 0: cond
                inst(
                    ValueType::RecordRef(0),
                    Operation::RecordNew {
                        schema: 0,
                        arguments: vec![],
                    },
                ), // 1: a
                inst(ValueType::Unit, Operation::If(0)),       // 2
                inst(ValueType::Unit, Operation::Else(vec![1])), // 3: then returns a
                inst(
                    ValueType::RecordRef(0),
                    Operation::RecordNew {
                        schema: 0,
                        arguments: vec![],
                    },
                ), // 4: else alloc
                inst(ValueType::RecordRef(0), Operation::EndIf(vec![4])), // 5: b (aliases a!)
                inst(
                    ValueType::Int,
                    Operation::RecordField { value: 5, field: 0 },
                ), // 6 (b dies here)
                inst(
                    ValueType::RecordRef(0),
                    Operation::RecordNew {
                        schema: 0,
                        arguments: vec![],
                    },
                ), // 7: c (a is still live!)
                inst(
                    ValueType::Int,
                    Operation::RecordField { value: 1, field: 0 },
                ), // 8: reads a!
            ],
            state: 8,
            reply: 7,
        };
        let mut alias_analysis = RecordAnalysis::analyze(&aliased_fn);
        let mut alias_plan = aliased_fn.root_plan();
        alias_analysis.rewrite_root_plan(&aliased_fn, &mut alias_plan);
        let alias_donors = alias_analysis.compute_reuse_donors(&aliased_fn, &alias_plan);
        assert_eq!(alias_donors[7], None);
    }

    #[test]
    fn forwarded_death_read_still_donates_its_source() {
        // b1 (reg 3) is the CSE survivor and b2 (reg 4) forwards to it; the
        // forwarding replaces the load but not the consumption, so reg 4 is
        // still where `r` (reg 0) dies and the trailing RecordNew may reuse
        // its slot.
        let function = Function {
            instructions: vec![
                inst(ValueType::RecordRef(0), Operation::Argument(0)), // 0: r
                inst(ValueType::Int, Operation::Constant(1)),          // 1
                inst(ValueType::Int, Operation::Constant(2)),          // 2
                inst(
                    ValueType::Int,
                    Operation::RecordField { value: 0, field: 0 },
                ), // 3: b1 (CSE survivor)
                inst(
                    ValueType::Int,
                    Operation::RecordField { value: 0, field: 0 },
                ), // 4: b2 -> forwarded, r dies here
                inst(
                    ValueType::RecordRef(0),
                    Operation::RecordNew {
                        schema: 0,
                        arguments: vec![1, 2],
                    },
                ), // 5: reuses 0
            ],
            state: 5,
            reply: 5,
        };
        let mut analysis = RecordAnalysis::analyze(&function);
        assert_eq!(analysis.forwarded[4], Some(3));
        let mut plan = function.root_plan();
        analysis.rewrite_root_plan(&function, &mut plan);
        let donors = analysis.compute_reuse_donors(&function, &plan);
        assert_eq!(donors[5], Some(0));
    }

    #[test]
    fn aliased_operand_is_not_reused_as_donor() {
        // `x` (reg 1) is aliased through an `if` merge into `m` (reg 6). After
        // `x` dies at its field read (reg 7), `y = RecordNew(m, ..)` (reg 8)
        // consumes `m` as its last use; static analysis must refuse `x` as a
        // reuse donor because `m` is in `x`'s alias class.
        let function = Function {
            instructions: vec![
                inst(ValueType::Bool, Operation::Argument(0)), // 0: cond
                inst(ValueType::RecordRef(0), Operation::Argument(1)), // 1: x
                inst(ValueType::Int, Operation::Constant(7)),  // 2: c
                inst(ValueType::Unit, Operation::If(0)),       // 3
                inst(ValueType::Unit, Operation::Else(vec![1])), // 4
                inst(ValueType::RecordRef(0), Operation::EndIf(vec![1])), // 5: m (alias of x)
                inst(
                    ValueType::Int,
                    Operation::RecordField { value: 1, field: 0 },
                ), // 6: x dies here
                inst(
                    ValueType::RecordRef(0),
                    Operation::RecordNew {
                        schema: 0,
                        arguments: vec![5, 2],
                    },
                ), // 7: consumes m (alias of x), must not reuse x
            ],
            state: 7,
            reply: 7,
        };
        let mut analysis = RecordAnalysis::analyze(&function);
        let mut plan = function.root_plan();
        analysis.rewrite_root_plan(&function, &mut plan);
        let donors = analysis.compute_reuse_donors(&function, &plan);
        assert_eq!(donors[7], None);
    }

    #[test]
    fn loop_exit_phi_merges_with_pre_loop_alias_class() {
        // `x` (reg 1) enters a loop that may execute zero iterations. After
        // `EndLoop` produces `x_exit` (reg 4), `x` is still returned as state,
        // so `x_exit` and `x` must share an alias class and `inplace_safe`
        // must refuse in-place mutation on `x_exit`.
        let function = Function {
            instructions: vec![
                inst(ValueType::Bool, Operation::Argument(0)),          // 0: cond
                inst(ValueType::BytesRef, Operation::Argument(1)),      // 1: x
                inst(ValueType::BytesRef, Operation::Loop(vec![1])),    // 2: header phi
                inst(ValueType::Unit, Operation::While(0)),             // 3: exit check
                inst(ValueType::BytesRef, Operation::EndLoop(vec![2])), // 4: x_exit
                inst(ValueType::Int, Operation::Constant(0)),           // 5: offset
                inst(ValueType::Int, Operation::Constant(42)),          // 6: byte
                inst(ValueType::BytesRef, Operation::ReplaceByte([4, 5, 6])), // 7: mutating x_exit while x (reg 1) is still live as state
            ],
            state: 1,
            reply: 7,
        };
        let mut analysis = RecordAnalysis::analyze(&function);
        let mut plan = function.root_plan();
        analysis.rewrite_root_plan(&function, &mut plan);
        assert_eq!(analysis.alias_class(1), analysis.alias_class(4));
        assert!(!analysis.inplace_safe(4, 7, &[], function.state, function.reply));
    }

    #[test]
    fn retract_elided_recursively_unelides_nested_operands() {
        // Nested elided records `r1 = RecordNew(a, b)` and `r2 = RecordNew(r1, c)`.
        // Pre-SRA `plan.capacity` is 3 (at reg 3: a, b, c), whereas at reg 6
        // `live` is `[r2, d]` (2 roots) and expanding `r2` yields `[a, b, c, d]`
        // (4 roots > 3). Retracting `r2` must also retract `r1` so codegen does
        // not pass a null handle `0` to `RecordNew(r1, c)`.
        let function = Function {
            instructions: vec![
                inst(ValueType::BytesRef, Operation::Argument(0)), // 0: a
                inst(ValueType::BytesRef, Operation::Argument(1)), // 1: b
                inst(ValueType::BytesRef, Operation::Argument(2)), // 2: c
                inst(
                    ValueType::RecordRef(0),
                    Operation::RecordNew {
                        schema: 0,
                        arguments: vec![0, 1],
                    },
                ), // 3: r1
                inst(
                    ValueType::RecordRef(1),
                    Operation::RecordNew {
                        schema: 1,
                        arguments: vec![3, 2],
                    },
                ), // 4: r2
                inst(ValueType::Int, Operation::Constant(0)), // 5: zero
                inst(ValueType::ListRef, Operation::EmptyInts), // 6: d (live: r2)
                inst(ValueType::Bool, Operation::IsEmptyInts(6)), // 7: live: r2, d -> expands to a,b,c,d (4 > 3)
                inst(
                    ValueType::RecordRef(0),
                    Operation::RecordField { value: 4, field: 0 },
                ), // 8: forwards to r1
                inst(
                    ValueType::BytesRef,
                    Operation::RecordField { value: 8, field: 0 },
                ), // 9: forwards to a
                inst(ValueType::Int, Operation::BytesLen(9)), // 10
            ],
            state: 6,
            reply: 10,
        };
        let mut analysis = RecordAnalysis::analyze(&function);
        assert!(analysis.elided[3]);
        assert!(analysis.elided[4]);
        let mut plan = function.root_plan();
        let cap = plan.capacity;
        assert_eq!(cap, 3);
        analysis.rewrite_root_plan_bounded(&function, &mut plan, cap);
        assert!(!analysis.elided[4]);
        assert!(!analysis.elided[3]);
    }
}
