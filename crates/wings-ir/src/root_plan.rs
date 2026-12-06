use super::{Function, Operation, Register, RootPlan, operands};

pub(super) fn build(function: &Function) -> RootPlan {
    let mut graph = Graph::new(function);
    graph.solve();
    graph.finish()
}

#[derive(Clone, PartialEq, Eq)]
struct BitSet {
    words: Vec<u64>,
}

impl BitSet {
    fn new(word_count: usize) -> Self {
        Self {
            words: vec![0u64; word_count],
        }
    }

    #[inline]
    fn insert(&mut self, reg: Register) {
        let word = reg >> 6;
        if let Some(slot) = self.words.get_mut(word) {
            *slot |= 1u64 << (reg & 63);
        }
    }

    #[inline]
    fn clear(&mut self) {
        self.words.fill(0);
    }

    #[inline]
    fn union_with(&mut self, other: &Self) {
        for (dst, &src) in self.words.iter_mut().zip(&other.words) {
            *dst |= src;
        }
    }

    #[inline]
    fn difference_with(&mut self, other: &Self) {
        for (dst, &src) in self.words.iter_mut().zip(&other.words) {
            *dst &= !src;
        }
    }

    #[inline]
    fn union_intersect(&mut self, a: &Self, b: &Self) {
        for ((dst, &wa), &wb) in self.words.iter_mut().zip(&a.words).zip(&b.words) {
            *dst |= wa & wb;
        }
    }

    fn to_vec(&self) -> Vec<Register> {
        let mut out = Vec::new();
        for (w, &word) in self.words.iter().enumerate() {
            let mut bits = word;
            let base = w << 6;
            while bits != 0 {
                let bit = bits.trailing_zeros() as usize;
                bits &= bits - 1;
                out.push(base + bit);
            }
        }
        out
    }
}

#[derive(Clone, PartialEq, Eq)]
struct Edge {
    target: usize,
    phi_inputs: BitSet,
}

struct Node {
    successors: Vec<Edge>,
    uses: BitSet,
    definitions: BitSet,
    defined_before_poll: bool,
    live_out: BitSet,
    required_in: BitSet,
    at: BitSet,
}

impl Node {
    fn new(word_count: usize) -> Self {
        Self {
            successors: Vec::new(),
            uses: BitSet::new(word_count),
            definitions: BitSet::new(word_count),
            defined_before_poll: false,
            live_out: BitSet::new(word_count),
            required_in: BitSet::new(word_count),
            at: BitSet::new(word_count),
        }
    }
}

enum Region {
    Branch {
        if_node: usize,
        else_node: Option<(usize, Vec<Register>)>,
    },
    Loop {
        header: usize,
        while_node: Option<(usize, Vec<Register>)>,
    },
}

struct Graph<'a> {
    function: &'a Function,
    word_count: usize,
    nodes: Vec<Node>,
}

impl<'a> Graph<'a> {
    fn new(function: &'a Function) -> Self {
        let word_count = function.instructions.len().div_ceil(64);
        let mut graph = Self {
            function,
            word_count,
            nodes: (0..=function.instructions.len())
                .map(|_| Node::new(word_count))
                .collect(),
        };
        graph.construct();
        graph
    }

    fn point(&mut self, index: usize, arity: usize) -> usize {
        let instruction = &self.function.instructions[index];
        let mut result = Node::new(self.word_count);
        let before_poll = matches!(
            instruction.operation,
            Operation::Loop(_) | Operation::EndIf(_)
        );
        result.definitions = self.references(index..index + arity);
        result.defined_before_poll = before_poll;
        if !before_poll {
            result.uses = self.references(operands(&instruction.operation));
        }
        self.nodes[index] = result;
        index
    }

    fn virtual_node(&mut self, definitions: BitSet) -> usize {
        let index = self.nodes.len();
        let mut node = Node::new(self.word_count);
        node.definitions = definitions;
        self.nodes.push(node);
        index
    }

    fn connect(&mut self, from: usize, target: usize, phi_inputs: &[Register]) {
        let phi_inputs = self.references(phi_inputs.iter().copied());
        self.nodes[from]
            .successors
            .push(Edge { target, phi_inputs });
    }

    fn fallthrough(&mut self, from: Option<usize>, target: usize, phi_inputs: &[Register]) {
        if let Some(from) = from {
            self.connect(from, target, phi_inputs);
        }
    }

    fn references(&self, registers: impl IntoIterator<Item = Register>) -> BitSet {
        let mut set = BitSet::new(self.word_count);
        for register in registers {
            if self.is_reference(register) {
                set.insert(register);
            }
        }
        set
    }

    fn is_reference(&self, register: Register) -> bool {
        self.function
            .instructions
            .get(register)
            .is_some_and(|instruction| instruction.ty.is_reference())
    }

    fn construct(&mut self) {
        let mut current = None;
        let mut regions = Vec::new();
        for index in 0..self.function.instructions.len() {
            let operation = &self.function.instructions[index].operation;
            match *operation {
                Operation::PhiValue(_) => {}
                Operation::Loop(ref initials) => {
                    let arity = initials.len();
                    let header = self.point(index, arity);
                    self.fallthrough(current, header, initials);
                    current = Some(header);
                    regions.push(Region::Loop {
                        header,
                        while_node: None,
                    });
                }
                Operation::While(_, ref exit_values) => {
                    let while_node = self.point(index, 1);
                    self.fallthrough(current, while_node, &[]);
                    current = Some(while_node);
                    if let Some(Region::Loop {
                        while_node: tested, ..
                    }) = regions.last_mut()
                    {
                        *tested = Some((while_node, exit_values.clone()));
                    }
                }
                Operation::EndLoop(ref values) => {
                    let arity = values.len();
                    let mut node = Node::new(self.word_count);
                    node.uses = self.references(operands(operation));
                    self.nodes[index] = node;
                    self.fallthrough(current, index, &[]);
                    let Some(Region::Loop { header, while_node }) = regions.pop() else {
                        current = Some(index);
                        continue;
                    };
                    self.connect(index, header, values);
                    let definitions = self.references(index..index + arity);
                    let after = self.virtual_node(definitions);
                    if let Some((while_node, exit_values)) = while_node {
                        self.connect(while_node, after, &exit_values);
                    }
                    current = Some(after);
                }
                Operation::If(_) => {
                    let if_node = self.point(index, 1);
                    self.fallthrough(current, if_node, &[]);
                    current = Some(if_node);
                    regions.push(Region::Branch {
                        if_node,
                        else_node: None,
                    });
                }
                Operation::Else(ref values) => {
                    let else_node = self.point(index, 1);
                    self.fallthrough(current, else_node, &[]);
                    let after_else = self.virtual_node(BitSet::new(self.word_count));
                    if let Some(Region::Branch {
                        if_node,
                        else_node: slot,
                    }) = regions.last_mut()
                    {
                        self.connect(*if_node, after_else, &[]);
                        *slot = Some((else_node, values.clone()));
                    }
                    current = Some(after_else);
                }
                Operation::EndIf(ref values) => {
                    let merge = self.point(index, values.len());
                    self.fallthrough(current, merge, values);
                    if let Some(Region::Branch {
                        else_node: Some((else_node, else_values)),
                        ..
                    }) = regions.pop()
                    {
                        self.connect(else_node, merge, &else_values);
                    }
                    current = Some(merge);
                }
                _ => {
                    let point = self.point(index, 1);
                    self.fallthrough(current, point, &[]);
                    current = Some(point);
                }
            }
        }

        let final_node = self.function.instructions.len();
        let mut final_point = Node::new(self.word_count);
        final_point.uses = self.references(
            [self.function.state, self.function.reply]
                .into_iter()
                .filter(|register| *register < self.function.instructions.len()),
        );
        self.nodes[final_node] = final_point;
        self.fallthrough(current, final_node, &[]);
    }

    fn solve(&mut self) {
        let mut live_out = BitSet::new(self.word_count);
        let mut required_in = BitSet::new(self.word_count);
        let mut at = BitSet::new(self.word_count);
        loop {
            let mut changed = false;
            for index in (0..self.nodes.len()).rev() {
                live_out.clear();
                for edge_idx in 0..self.nodes[index].successors.len() {
                    let target = self.nodes[index].successors[edge_idx].target;
                    live_out.union_with(&self.nodes[target].required_in);
                    live_out.union_with(&self.nodes[index].successors[edge_idx].phi_inputs);
                }

                required_in
                    .words
                    .copy_from_slice(&self.nodes[index].uses.words);
                required_in.union_with(&live_out);
                required_in.difference_with(&self.nodes[index].definitions);

                at.words.copy_from_slice(&required_in.words);
                if self.nodes[index].defined_before_poll {
                    at.union_intersect(&self.nodes[index].definitions, &live_out);
                }

                let node = &mut self.nodes[index];
                if node.live_out.words != live_out.words
                    || node.required_in.words != required_in.words
                    || node.at.words != at.words
                {
                    node.live_out.words.copy_from_slice(&live_out.words);
                    node.required_in.words.copy_from_slice(&required_in.words);
                    node.at.words.copy_from_slice(&at.words);
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }
    }

    fn finish(self) -> RootPlan {
        let instruction_count = self.function.instructions.len();
        let at: Vec<Vec<Register>> = self.nodes[..=instruction_count]
            .iter()
            .map(|node| node.at.to_vec())
            .collect();
        let capacity = at.iter().map(Vec::len).max().unwrap_or(0);
        RootPlan { at, capacity }
    }
}
