use crate::sra_alias::{compute_alias_classes, resolve};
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
    HeadRef(usize),
    TailRefs(usize),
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
                Operation::HeadRef(value) => {
                    let src = resolve(&forwarded, value);
                    if let Operation::PrependRef(head, _) = function.instructions[src].operation {
                        forwarded[index] = Some(resolve(&forwarded, head));
                        forwarded_use[src] = true;
                        continue;
                    }
                    let key = HeapReadKey::HeadRef(src);
                    if let Some(&prev) = seen_reads.get(&key) {
                        forwarded[index] = Some(prev);
                    } else {
                        seen_reads.insert(key, index);
                        seen_undo.push(key);
                    }
                }
                Operation::TailRefs(value) => {
                    let src = resolve(&forwarded, value);
                    if let Operation::PrependRef(_, tail) = function.instructions[src].operation {
                        forwarded[index] = Some(resolve(&forwarded, tail));
                        forwarded_use[src] = true;
                        continue;
                    }
                    let key = HeapReadKey::TailRefs(src);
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
                Operation::RecordNew { .. }
                    | Operation::PrependInt(_, _)
                    | Operation::PrependRef(_, _)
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
            Operation::PrependRef(head, tail) => {
                self.retract_elided(function, head);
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
                Operation::PrependRef(head, tail) => {
                    if function.instructions[head].ty.is_reference() {
                        self.expand_root(function, head, out);
                    }
                    if function.instructions[tail].ty.is_reference() {
                        self.expand_root(function, tail, out);
                    }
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
                    | Operation::While(_, _)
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
            | Operation::HeadRef(value)
            | Operation::TailRefs(value)
            | Operation::IsEmptyInts(value) = *op
            {
                let cand = resolve(&self.forwarded, value);
                let reusable_shape = match &function.instructions[cand].operation {
                    Operation::EmptyInts => false,
                    Operation::RecordNew { arguments, .. } => {
                        arguments.len() <= wings_abi::HEAP_SLOT_INLINE_FIELDS
                    }
                    _ => true,
                };
                if reusable_shape
                    && matches!(
                        function.instructions[cand].ty,
                        wings_abi::ValueType::RecordRef(_) | wings_abi::ValueType::ListRef
                    )
                    && !self.elided[cand]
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
                Operation::PrependInt(_, _) | Operation::PrependRef(_, _) => true,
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
            } else if op.is_effect()
                || matches!(
                    op,
                    Operation::Collect
                        | Operation::Fail(_)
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
                )
            {
                // Any intervening runtime allocation, GC, or effect may reclaim
                // the dead donor slot before the next inline allocation.
                recent_dead = None;
            }
        }
        donors
    }
}

#[cfg(test)]
mod donor_tests;
#[cfg(test)]
mod tests;
