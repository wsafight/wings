use super::*;

impl ShadowRoots {
    #[inline]
    pub(crate) fn is_empty(&self) -> bool {
        self.count == 0
    }

    #[inline]
    pub(crate) fn is_expanded(&self) -> bool {
        !self.slots.is_empty()
    }

    pub(crate) fn shrink_to_min(&mut self) -> bool {
        if self.count == 0 && !self.slots.is_empty() {
            self.slots = Box::new([]);
            return true;
        }
        false
    }

    pub(crate) fn replace(&mut self, values: &[Option<HeapRef>]) {
        self.try_replace(values).expect("shadow root growth");
    }

    pub(crate) fn try_replace(&mut self, values: &[Option<HeapRef>]) -> Result<(), String> {
        if values.is_empty() {
            if self.count != 0 {
                self.slots[..self.count].fill(0);
                self.count = 0;
            }
            return Ok(());
        }
        if values.len() > self.max_capacity {
            return Err("shadow roots exceed maximum capacity".into());
        }
        if values.len() > self.slots.len() {
            let next_cap = values.len().next_power_of_two().min(self.max_capacity);
            self.slots = allocate_array(next_cap, 0u64)?;
        }
        for (dst, src) in self.slots.iter_mut().zip(values.iter()) {
            *dst = src.map_or(0, HeapRef::encoded);
        }
        self.slots[values.len()..self.count.max(values.len())].fill(0);
        self.count = values.len();
        Ok(())
    }

    pub(crate) fn try_replace_encoded(&mut self, values: &[u64]) -> Result<(), ()> {
        if values.len() > self.max_capacity {
            return Err(());
        }
        if values.len() > self.slots.len() {
            let next_cap = values.len().next_power_of_two().min(self.max_capacity);
            self.slots = allocate_array(next_cap, 0u64).map_err(|_| ())?;
        }
        self.slots[..values.len()].copy_from_slice(values);
        self.slots[values.len()..self.count.max(values.len())].fill(0);
        self.count = values.len();
        Ok(())
    }

    pub fn new(heap: &RecordHeap, capacity: usize) -> Result<Self, String> {
        if !(1..=MAX_ROOTS).contains(&capacity) {
            return Err("shadow roots require 1..=64 slots".into());
        }
        Self::allocate(heap, capacity, capacity)
    }

    pub(crate) fn with_state_root(heap: &RecordHeap) -> Result<Self, String> {
        Self::allocate(heap, 0, MAX_ROOTS + 65)
    }

    fn allocate(
        heap: &RecordHeap,
        initial_capacity: usize,
        max_capacity: usize,
    ) -> Result<Self, String> {
        let bytes = std::mem::size_of::<Self>() + max_capacity * std::mem::size_of::<u64>();
        let charge = heap.account.reserve(Resources {
            bytes: bytes as u64,
            ..Resources::default()
        })?;
        let slots = if initial_capacity == 0 {
            Box::new([])
        } else {
            allocate_array(initial_capacity, 0u64)?
        };
        Ok(Self {
            heap: heap.identity,
            slots,
            max_capacity,
            count: 0,
            charge,
        })
    }

    pub fn frame(&mut self) -> RootFrame<'_> {
        let base = self.count;
        RootFrame { roots: self, base }
    }

    pub fn charged_bytes(&self) -> u64 {
        self.charge.amount().bytes
    }
}

impl RootFrame<'_> {
    pub fn push(&mut self, heap: &RecordHeap, reference: HeapRef) -> Result<usize, String> {
        self.check_reference(heap, reference)?;
        if self.roots.count == self.roots.slots.len() {
            return Err("shadow root capacity exhausted".into());
        }
        let index = self.roots.count;
        self.roots.slots[index] = reference.encoded();
        self.roots.count += 1;
        Ok(index - self.base)
    }

    pub fn set(
        &mut self,
        heap: &RecordHeap,
        index: usize,
        reference: HeapRef,
    ) -> Result<(), String> {
        if index >= self.roots.count - self.base {
            return Err("shadow root index out of bounds".into());
        }
        self.check_reference(heap, reference)?;
        self.roots.slots[self.base + index] = reference.encoded();
        Ok(())
    }

    pub fn frame(&mut self) -> RootFrame<'_> {
        self.roots.frame()
    }

    pub fn collect(&self, heap: &mut RecordHeap) -> Result<CollectionStats, String> {
        heap.collect(self.roots)
    }

    fn check_reference(&self, heap: &RecordHeap, reference: HeapRef) -> Result<(), String> {
        if heap.identity != self.roots.heap {
            return Err("shadow roots belong to a different heap".into());
        }
        heap.validate(reference).map(|_| ())
    }
}

impl Drop for RootFrame<'_> {
    fn drop(&mut self) {
        self.roots.slots[self.base..self.roots.count].fill(0);
        self.roots.count = self.base;
    }
}
