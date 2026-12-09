use crate::module_image::LoadedCodeImage;

const MANAGED_ENTRY_MIN_BYTES: usize = 4;

#[derive(Clone, Copy, Default)]
pub(crate) struct DirectHandlerMeta {
    pub base_steps: u64,
    pub flags: u64,
}

impl DirectHandlerMeta {
    #[inline]
    pub(crate) fn uses_inline_effects(self) -> bool {
        (self.flags & (1u64 << 33)) != 0
    }

    pub(crate) fn max_steps(self, heap: Option<&crate::aot_heap::AotHeap>) -> Option<u64> {
        if self.base_steps == 0 {
            return None;
        }
        let uses_heap = (self.flags & 1) != 0;
        if !uses_heap {
            return Some(self.base_steps);
        }
        let heap = heap?;
        let stats = heap.stats();
        let chunk_scan = (stats.capacity.div_ceil(16) as u64).max(1);
        let gc_steps = 3 * chunk_scan + (stats.capacity as u64) + 2;
        let state_byte_copies = (self.flags >> 1) & 0xFFFF;
        let record_allocs = (self.flags >> 17) & 0xFFFF;
        let copy_steps = if state_byte_copies != 0 {
            let state_len = heap.committed_bytes_len()?;
            let per_copy = (state_len.div_ceil(256) as u64).max(1) + 2 * chunk_scan + gc_steps;
            state_byte_copies.checked_mul(per_copy)?
        } else {
            0
        };
        let alloc_steps = record_allocs.checked_mul(2 * chunk_scan + gc_steps)?;
        self.base_steps
            .checked_add(copy_steps)?
            .checked_add(alloc_steps)
    }
}

pub(super) fn required_entry_symbol(
    image: &LoadedCodeImage,
    name: &str,
    kind: &str,
) -> Result<*const u8, String> {
    let ptr = image
        .symbol(name)
        .ok_or_else(|| format!("missing {kind} symbol: {name}"))?;
    let available = image
        .symbol_available(name)
        .ok_or_else(|| format!("entry symbol has no mapped section: {name}"))?;
    if available < MANAGED_ENTRY_MIN_BYTES {
        return Err(format!("entry symbol lies outside its section: {name}"));
    }
    Ok(ptr)
}

pub(super) fn optional_entry_symbol(
    image: &LoadedCodeImage,
    name: &str,
) -> Result<Option<*const u8>, String> {
    let Some(ptr) = image.symbol(name) else {
        return Ok(None);
    };
    let available = image
        .symbol_available(name)
        .ok_or_else(|| format!("entry symbol has no mapped section: {name}"))?;
    if available < MANAGED_ENTRY_MIN_BYTES {
        return Err(format!("entry symbol lies outside its section: {name}"));
    }
    Ok(Some(ptr))
}
