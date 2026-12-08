mod reloc;

use std::collections::HashMap;
use std::fs::File;
use std::io::Read;
use std::path::Path;
use std::ptr::NonNull;

use object::{
    Architecture, BinaryFormat, Object, ObjectKind, ObjectSection, ObjectSymbol, RelocationTarget,
    SectionIndex, SectionKind, SymbolKind,
};
use wings_artifact::MAX_LIBRARY_BYTES;

use self::reloc::{apply_relocation, emit_veneer, is_got_relocation};
use crate::{Reservation, ResourceAccount, Resources};

#[cfg(target_os = "macos")]
unsafe extern "C" {
    fn sys_icache_invalidate(start: *mut libc::c_void, len: libc::size_t);
}

#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
unsafe extern "C" {
    fn __clear_cache(start: *mut libc::c_void, end: *mut libc::c_void);
}

pub(crate) struct LoadedCodeImage {
    base: NonNull<u8>,
    mapped_bytes: usize,
    symbols: HashMap<String, usize>,
    _charge: Option<Reservation>,
}

// SAFETY: The mapped code and read-only data pages are immutable once
// protected as RX / RO, and the symbol table is read-only after construction.
unsafe impl Send for LoadedCodeImage {}
unsafe impl Sync for LoadedCodeImage {}

impl Drop for LoadedCodeImage {
    fn drop(&mut self) {
        if self.mapped_bytes != 0 {
            unsafe {
                let _ = libc::munmap(self.base.as_ptr().cast(), self.mapped_bytes);
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum GotKey {
    Symbol(usize),
}

impl LoadedCodeImage {
    pub(crate) fn load(
        path: &Path,
        file_bytes: u64,
        vm: Option<&ResourceAccount>,
    ) -> Result<Self, String> {
        let length = usize::try_from(file_bytes).map_err(|_| "module object size overflow")?;
        if file_bytes > MAX_LIBRARY_BYTES {
            return Err("module object exceeds 64 MiB".into());
        }
        let mut bytes = Vec::new();
        bytes
            .try_reserve_exact(length)
            .map_err(|error| error.to_string())?;
        bytes.resize(length, 0);
        File::open(path)
            .and_then(|mut file| file.read_exact(&mut bytes))
            .map_err(|error| error.to_string())?;
        Self::load_bytes(&bytes, vm)
    }

    pub(crate) fn load_bytes(bytes: &[u8], vm: Option<&ResourceAccount>) -> Result<Self, String> {
        if bytes.len() as u64 > MAX_LIBRARY_BYTES {
            return Err("module object exceeds 64 MiB".into());
        }
        let page = usize::try_from(unsafe { libc::sysconf(libc::_SC_PAGESIZE) })
            .map_err(|_| "failed to query OS page size")?;
        if !page.is_power_of_two() {
            return Err("unsupported OS page size".into());
        }

        let obj = object::File::parse(bytes).map_err(|error| format!("parse object: {error}"))?;
        validate_object_header(&obj)?;

        let mut text_sections = Vec::new();
        let mut ro_sections = Vec::new();
        let mut rw_sections = Vec::new();

        for section in obj.sections() {
            if section.size() == 0 {
                continue;
            }
            let section_name = section.name().unwrap_or("");
            if is_unwind_section(section_name, section.kind()) {
                continue;
            }
            match section.kind() {
                SectionKind::Text => text_sections.push(section.index()),
                SectionKind::ReadOnlyData
                | SectionKind::ReadOnlyString
                | SectionKind::ReadOnlyDataWithRel => ro_sections.push(section.index()),
                SectionKind::Data | SectionKind::UninitializedData => {
                    rw_sections.push(section.index())
                }
                SectionKind::Metadata
                | SectionKind::Debug
                | SectionKind::DebugString
                | SectionKind::Other
                | SectionKind::OtherString
                | SectionKind::Linker
                | SectionKind::Note
                | SectionKind::Unknown => {}
                other => {
                    return Err(format!("unsupported object section kind: {other:?}"));
                }
            }
        }
        if text_sections.is_empty() {
            return Err("module object has no executable text section".into());
        }

        let mut external_addrs: HashMap<String, usize> = HashMap::new();
        let mut got_targets: Vec<GotKey> = Vec::new();
        let mut got_index_map: HashMap<GotKey, usize> = HashMap::new();
        let mut veneer_targets: Vec<usize> = Vec::new();
        let mut veneer_index_map: HashMap<usize, usize> = HashMap::new();

        for sec_idx in text_sections
            .iter()
            .chain(ro_sections.iter())
            .chain(rw_sections.iter())
        {
            let section = obj
                .section_by_index(*sec_idx)
                .map_err(|error| error.to_string())?;
            for (_, reloc) in section.relocations() {
                if let RelocationTarget::Symbol(sym_idx) = reloc.target() {
                    let sym = obj
                        .symbol_by_index(sym_idx)
                        .map_err(|error| error.to_string())?;
                    if sym.is_undefined() {
                        let raw_name = sym.name().map_err(|error| error.to_string())?;
                        let canonical = strip_symbol_prefix(raw_name);
                        let addr = resolve_builtin_external(canonical)?;
                        external_addrs.insert(raw_name.to_string(), addr);
                        veneer_index_map.entry(addr).or_insert_with(|| {
                            let idx = veneer_targets.len();
                            veneer_targets.push(addr);
                            idx
                        });
                    }
                    if is_got_relocation(reloc.flags()) {
                        let key = GotKey::Symbol(sym_idx.0);
                        got_index_map.entry(key).or_insert_with(|| {
                            let idx = got_targets.len();
                            got_targets.push(key);
                            idx
                        });
                    }
                }
            }
        }

        let mut section_offsets: HashMap<SectionIndex, usize> = HashMap::new();
        let mut cursor = 0usize;

        for &sec_idx in &text_sections {
            let section = obj
                .section_by_index(sec_idx)
                .map_err(|error| error.to_string())?;
            cursor = align_up(cursor, section_align(section.align())?)?;
            section_offsets.insert(sec_idx, cursor);
            let size = usize::try_from(section.size()).map_err(|_| "section size overflow")?;
            cursor = cursor.checked_add(size).ok_or("code layout overflow")?;
        }

        let veneer_base = align_up(cursor, 16)?;
        let veneer_stride = 16usize;
        cursor = veneer_base
            .checked_add(
                veneer_targets
                    .len()
                    .checked_mul(veneer_stride)
                    .ok_or("veneer table overflow")?,
            )
            .ok_or("code layout overflow")?;
        let code_len = align_up(cursor.max(1), page)?;

        cursor = code_len;
        for &sec_idx in &ro_sections {
            let section = obj
                .section_by_index(sec_idx)
                .map_err(|error| error.to_string())?;
            cursor = align_up(cursor, section_align(section.align())?)?;
            section_offsets.insert(sec_idx, cursor);
            let size = usize::try_from(section.size()).map_err(|_| "section size overflow")?;
            cursor = cursor.checked_add(size).ok_or("rodata layout overflow")?;
        }
        let got_base = align_up(cursor, 8)?;
        cursor = got_base
            .checked_add(
                got_targets
                    .len()
                    .checked_mul(8)
                    .ok_or("GOT table overflow")?,
            )
            .ok_or("rodata layout overflow")?;
        let ro_end = if cursor > code_len {
            align_up(cursor, page)?
        } else {
            code_len
        };
        let ro_len = ro_end - code_len;

        cursor = ro_end;
        for &sec_idx in &rw_sections {
            let section = obj
                .section_by_index(sec_idx)
                .map_err(|error| error.to_string())?;
            cursor = align_up(cursor, section_align(section.align())?)?;
            section_offsets.insert(sec_idx, cursor);
            let size = usize::try_from(section.size()).map_err(|_| "section size overflow")?;
            cursor = cursor.checked_add(size).ok_or("rwdata layout overflow")?;
        }
        let total_len = if cursor > ro_end {
            align_up(cursor, page)?
        } else {
            ro_end
        };

        if total_len as u64 > MAX_LIBRARY_BYTES {
            return Err("mapped module image exceeds 64 MiB".into());
        }

        let charge = vm
            .map(|vm| {
                vm.reserve(Resources {
                    bytes: total_len as u64,
                    ..Resources::default()
                })
            })
            .transpose()?;

        let raw = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                total_len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANON,
                -1,
                0,
            )
        };
        if raw == libc::MAP_FAILED {
            return Err(format!(
                "mmap module code image: {}",
                std::io::Error::last_os_error()
            ));
        }
        let base = NonNull::new(raw.cast::<u8>())
            .ok_or_else(|| "mmap returned null pointer".to_string())?;

        let mut image = Self {
            base,
            mapped_bytes: total_len,
            symbols: HashMap::new(),
            _charge: charge,
        };
        let base_addr = base.as_ptr() as usize;

        for (&sec_idx, &offset) in &section_offsets {
            let section = obj
                .section_by_index(sec_idx)
                .map_err(|error| error.to_string())?;
            if section.kind() == SectionKind::UninitializedData {
                continue;
            }
            let data = section.data().map_err(|error| error.to_string())?;
            if !data.is_empty() {
                unsafe {
                    std::ptr::copy_nonoverlapping(
                        data.as_ptr(),
                        base.as_ptr().add(offset),
                        data.len(),
                    );
                }
            }
        }

        for (idx, &target_addr) in veneer_targets.iter().enumerate() {
            let offset = veneer_base + idx * veneer_stride;
            emit_veneer(unsafe { base.as_ptr().add(offset) }, target_addr)?;
        }

        let mut sym_addrs: HashMap<usize, usize> = HashMap::new();
        for sym in obj.symbols() {
            if let Some(sec_idx) = sym.section_index() {
                if let Some(&sec_off) = section_offsets.get(&sec_idx) {
                    let section = obj
                        .section_by_index(sec_idx)
                        .map_err(|error| error.to_string())?;
                    let rel_sym_addr = sym
                        .address()
                        .checked_sub(section.address())
                        .ok_or("symbol address precedes section base")?;
                    let sym_off =
                        usize::try_from(rel_sym_addr).map_err(|_| "symbol offset overflow")?;
                    let addr = base_addr
                        .checked_add(sec_off)
                        .and_then(|a| a.checked_add(sym_off))
                        .ok_or("symbol address overflow")?;
                    sym_addrs.insert(sym.index().0, addr);
                    if sym.is_global()
                        && matches!(
                            sym.kind(),
                            SymbolKind::Text | SymbolKind::Data | SymbolKind::Unknown
                        )
                    {
                        if let Ok(raw_name) = sym.name() {
                            let name = strip_symbol_prefix(raw_name);
                            if !name.is_empty() {
                                image.symbols.insert(name.to_string(), addr);
                            }
                        }
                    }
                }
            } else if sym.is_undefined() {
                if let Ok(raw_name) = sym.name() {
                    if let Some(&addr) = external_addrs.get(raw_name) {
                        sym_addrs.insert(sym.index().0, addr);
                    }
                }
            }
        }

        for (idx, key) in got_targets.iter().enumerate() {
            let target_addr = match key {
                GotKey::Symbol(sym_raw_idx) => *sym_addrs
                    .get(sym_raw_idx)
                    .ok_or("unresolved GOT symbol target")?,
            };
            let slot_ptr = unsafe { base.as_ptr().add(got_base + idx * 8).cast::<u64>() };
            unsafe {
                slot_ptr.write_unaligned(target_addr as u64);
            }
        }

        for (&sec_idx, &sec_off) in &section_offsets {
            let section = obj
                .section_by_index(sec_idx)
                .map_err(|error| error.to_string())?;
            for (rel_off, reloc) in section.relocations() {
                let rel_off = usize::try_from(rel_off).map_err(|_| "relocation offset overflow")?;
                let patch_off = sec_off
                    .checked_add(rel_off)
                    .ok_or("relocation patch offset overflow")?;
                if patch_off >= total_len {
                    return Err("relocation offset out of mapped bounds".into());
                }
                let patch_ptr = unsafe { base.as_ptr().add(patch_off) };
                let patch_addr = base_addr + patch_off;

                let (target_addr, is_external) = match reloc.target() {
                    RelocationTarget::Symbol(sym_idx) => {
                        let sym = obj
                            .symbol_by_index(sym_idx)
                            .map_err(|error| error.to_string())?;
                        let addr = *sym_addrs.get(&sym_idx.0).ok_or_else(|| {
                            format!("unresolved relocation symbol: {:?}", sym.name())
                        })?;
                        (addr, sym.is_undefined())
                    }
                    RelocationTarget::Section(target_sec) => {
                        let off = *section_offsets
                            .get(&target_sec)
                            .ok_or("relocation references unmapped section")?;
                        (base_addr + off, false)
                    }
                    RelocationTarget::Absolute => (0usize, false),
                    other => {
                        return Err(format!("unsupported relocation target: {other:?}"));
                    }
                };

                let got_slot_addr = if is_got_relocation(reloc.flags()) {
                    if let RelocationTarget::Symbol(sym_idx) = reloc.target() {
                        got_index_map
                            .get(&GotKey::Symbol(sym_idx.0))
                            .map(|&idx| base_addr + got_base + idx * 8)
                    } else {
                        None
                    }
                } else {
                    None
                };

                let veneer_addr = if is_external {
                    veneer_index_map
                        .get(&target_addr)
                        .map(|&idx| base_addr + veneer_base + idx * veneer_stride)
                } else {
                    None
                };

                apply_relocation(
                    patch_ptr,
                    patch_addr,
                    target_addr,
                    got_slot_addr,
                    veneer_addr,
                    &reloc,
                )?;
            }
        }

        let rc = unsafe {
            libc::mprotect(
                base.as_ptr().cast(),
                code_len,
                libc::PROT_READ | libc::PROT_EXEC,
            )
        };
        if rc != 0 {
            return Err(format!(
                "mprotect module code RX: {}",
                std::io::Error::last_os_error()
            ));
        }

        if ro_len != 0 {
            let rc = unsafe {
                libc::mprotect(base.as_ptr().add(code_len).cast(), ro_len, libc::PROT_READ)
            };
            if rc != 0 {
                return Err(format!(
                    "mprotect module rodata RO: {}",
                    std::io::Error::last_os_error()
                ));
            }
        }

        flush_icache(base.as_ptr(), code_len);

        Ok(image)
    }

    pub(crate) fn symbol(&self, name: &str) -> Option<*const u8> {
        self.symbols.get(name).map(|&addr| addr as *const u8)
    }

    #[allow(dead_code)]
    pub(crate) fn mapped_bytes(&self) -> u64 {
        self.mapped_bytes as u64
    }
}

fn is_unwind_section(name: &str, kind: SectionKind) -> bool {
    if matches!(kind, SectionKind::Elf(object::elf::SHT_X86_64_UNWIND)) {
        return true;
    }
    let name = name.rsplit(',').next().unwrap_or(name);
    matches!(
        name,
        ".eh_frame"
            | ".eh_frame_hdr"
            | ".gcc_except_table"
            | "__eh_frame"
            | "__compact_unwind"
            | "__unwind_info"
    )
}

fn validate_object_header(obj: &object::File<'_>) -> Result<(), String> {
    if obj.kind() != ObjectKind::Relocatable {
        return Err("module artifact must be a relocatable object file".into());
    }
    let expected_format = if cfg!(target_os = "macos") {
        BinaryFormat::MachO
    } else if cfg!(target_os = "linux") {
        BinaryFormat::Elf
    } else {
        return Err("unsupported host OS for in-memory code loader".into());
    };
    if obj.format() != expected_format {
        return Err("module object format does not match host OS".into());
    }
    let expected_arch = if cfg!(target_arch = "aarch64") {
        Architecture::Aarch64
    } else if cfg!(target_arch = "x86_64") {
        Architecture::X86_64
    } else {
        return Err("unsupported host architecture for in-memory code loader".into());
    };
    if obj.architecture() != expected_arch {
        return Err("module object architecture does not match host CPU".into());
    }
    Ok(())
}

fn strip_symbol_prefix(name: &str) -> &str {
    if cfg!(target_os = "macos") {
        name.strip_prefix('_').unwrap_or(name)
    } else {
        name
    }
}

fn resolve_builtin_external(name: &str) -> Result<usize, String> {
    match name {
        "memcpy" => Ok(libc::memcpy as *const () as usize),
        "memmove" => Ok(libc::memmove as *const () as usize),
        "memset" => Ok(libc::memset as *const () as usize),
        "memcmp" | "bcmp" => Ok(libc::memcmp as *const () as usize),
        other => Err(format!(
            "module object references unsupported external symbol: {other}"
        )),
    }
}

fn section_align(align: u64) -> Result<usize, String> {
    let align = usize::try_from(align.max(1)).map_err(|_| "section alignment overflow")?;
    if !align.is_power_of_two() || align > 65536 {
        return Err("unsupported section alignment".into());
    }
    Ok(align)
}

fn align_up(value: usize, align: usize) -> Result<usize, String> {
    value
        .checked_add(align - 1)
        .map(|v| v & !(align - 1))
        .ok_or_else(|| "module image layout overflow".into())
}

fn flush_icache(base: *mut u8, len: usize) {
    #[cfg(target_os = "macos")]
    unsafe {
        sys_icache_invalidate(base.cast(), len);
    }
    #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
    unsafe {
        __clear_cache(base.cast(), base.add(len).cast());
    }
    #[cfg(not(any(target_os = "macos", all(target_os = "linux", target_arch = "aarch64"))))]
    {
        let _ = (base, len);
    }
}

#[cfg(test)]
mod tests {
    use super::is_unwind_section;
    use object::SectionKind;

    #[test]
    fn unwind_sections_are_ignored_by_name_and_kind() {
        for name in [
            ".eh_frame",
            ".eh_frame_hdr",
            ".gcc_except_table",
            "__eh_frame",
            "__compact_unwind",
            "__LD,__compact_unwind",
            "__unwind_info",
        ] {
            assert!(is_unwind_section(name, SectionKind::ReadOnlyData));
        }
        assert!(is_unwind_section(
            ".debug_frame",
            SectionKind::Elf(object::elf::SHT_X86_64_UNWIND),
        ));
        assert!(!is_unwind_section("__const", SectionKind::ReadOnlyData));
        assert!(!is_unwind_section(".rodata", SectionKind::ReadOnlyData));
    }
}
