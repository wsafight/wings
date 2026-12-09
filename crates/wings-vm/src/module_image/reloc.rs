use object::RelocationFlags;

/// Number of bytes written by `apply_relocation` for a supported relocation.
///
/// `object` reports the immediate width for some types (for example 26 for a
/// branch instruction) and zero for others. Neither describes the containing
/// instruction or data word that the loader actually writes.
pub(super) fn patch_width(flags: RelocationFlags) -> Result<usize, String> {
    match flags {
        RelocationFlags::MachO {
            r_type, r_length, ..
        } => {
            #[cfg(target_arch = "aarch64")]
            {
                use object::macho::*;
                match r_type {
                    ARM64_RELOC_BRANCH26
                    | ARM64_RELOC_PAGE21
                    | ARM64_RELOC_PAGEOFF12
                    | ARM64_RELOC_GOT_LOAD_PAGE21
                    | ARM64_RELOC_GOT_LOAD_PAGEOFF12
                    | ARM64_RELOC_POINTER_TO_GOT => Ok(4),
                    ARM64_RELOC_UNSIGNED if r_length == 3 => Ok(8),
                    ARM64_RELOC_UNSIGNED => Err(format!(
                        "unsupported ARM64_RELOC_UNSIGNED length {r_length}"
                    )),
                    other => Err(format!("unsupported Mach-O ARM64 relocation type {other}")),
                }
            }
            #[cfg(target_arch = "x86_64")]
            {
                use object::macho::*;
                match r_type {
                    X86_64_RELOC_UNSIGNED if r_length == 3 => Ok(8),
                    X86_64_RELOC_UNSIGNED => Err(format!(
                        "unsupported X86_64_RELOC_UNSIGNED length {r_length}"
                    )),
                    X86_64_RELOC_BRANCH
                    | X86_64_RELOC_SIGNED
                    | X86_64_RELOC_SIGNED_1
                    | X86_64_RELOC_SIGNED_2
                    | X86_64_RELOC_SIGNED_4
                    | X86_64_RELOC_GOT_LOAD
                    | X86_64_RELOC_GOT => Ok(4),
                    other => Err(format!("unsupported Mach-O x86_64 relocation type {other}")),
                }
            }
            #[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
            {
                let _ = (r_type, r_length);
                Err("unsupported Mach-O architecture".into())
            }
        }
        RelocationFlags::Elf { r_type } => {
            #[cfg(target_arch = "aarch64")]
            {
                use object::elf::*;
                match r_type {
                    R_AARCH64_CALL26
                    | R_AARCH64_JUMP26
                    | R_AARCH64_ADR_PREL_PG_HI21
                    | R_AARCH64_ADD_ABS_LO12_NC
                    | R_AARCH64_LDST8_ABS_LO12_NC
                    | R_AARCH64_LDST16_ABS_LO12_NC
                    | R_AARCH64_LDST32_ABS_LO12_NC
                    | R_AARCH64_LDST64_ABS_LO12_NC
                    | R_AARCH64_LDST128_ABS_LO12_NC
                    | R_AARCH64_ADR_GOT_PAGE
                    | R_AARCH64_LD64_GOT_LO12_NC
                    | R_AARCH64_PREL32 => Ok(4),
                    R_AARCH64_ABS64 | R_AARCH64_PREL64 => Ok(8),
                    other => Err(format!("unsupported ELF AArch64 relocation type {other}")),
                }
            }
            #[cfg(target_arch = "x86_64")]
            {
                use object::elf::*;
                match r_type {
                    R_X86_64_64 => Ok(8),
                    R_X86_64_PC32
                    | R_X86_64_PLT32
                    | R_X86_64_GOTPCREL
                    | R_X86_64_GOTPCRELX
                    | R_X86_64_REX_GOTPCRELX => Ok(4),
                    other => Err(format!("unsupported ELF x86_64 relocation type {other}")),
                }
            }
            #[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
            {
                let _ = r_type;
                Err("unsupported ELF architecture".into())
            }
        }
        other => Err(format!("unsupported relocation flags: {other:?}")),
    }
}

pub(super) fn is_got_relocation(flags: RelocationFlags) -> bool {
    match flags {
        RelocationFlags::MachO { r_type, .. } => {
            if cfg!(target_arch = "aarch64") {
                matches!(
                    r_type,
                    object::macho::ARM64_RELOC_GOT_LOAD_PAGE21
                        | object::macho::ARM64_RELOC_GOT_LOAD_PAGEOFF12
                        | object::macho::ARM64_RELOC_POINTER_TO_GOT
                )
            } else {
                matches!(
                    r_type,
                    object::macho::X86_64_RELOC_GOT_LOAD | object::macho::X86_64_RELOC_GOT
                )
            }
        }
        RelocationFlags::Elf { r_type } => {
            if cfg!(target_arch = "aarch64") {
                matches!(
                    r_type,
                    object::elf::R_AARCH64_ADR_GOT_PAGE | object::elf::R_AARCH64_LD64_GOT_LO12_NC
                )
            } else {
                matches!(
                    r_type,
                    object::elf::R_X86_64_GOTPCREL
                        | object::elf::R_X86_64_GOTPCRELX
                        | object::elf::R_X86_64_REX_GOTPCRELX
                )
            }
        }
        _ => false,
    }
}

pub(super) fn emit_veneer(slot: *mut u8, target_addr: usize) -> Result<(), String> {
    #[cfg(target_arch = "aarch64")]
    {
        let ldr_x16: u32 = 0x5800_0050;
        let br_x16: u32 = 0xD61F_0200;
        unsafe {
            slot.cast::<u32>().write_unaligned(ldr_x16);
            slot.add(4).cast::<u32>().write_unaligned(br_x16);
            slot.add(8)
                .cast::<u64>()
                .write_unaligned(target_addr as u64);
        }
        Ok(())
    }
    #[cfg(target_arch = "x86_64")]
    {
        unsafe {
            *slot = 0xFF;
            *slot.add(1) = 0x25;
            slot.add(2).cast::<u32>().write_unaligned(0);
            slot.add(6)
                .cast::<u64>()
                .write_unaligned(target_addr as u64);
        }
        Ok(())
    }
    #[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
    {
        let _ = (slot, target_addr);
        Err("unsupported host architecture for call veneer".into())
    }
}

pub(super) fn apply_relocation(
    patch_ptr: *mut u8,
    patch_addr: usize,
    target_addr: usize,
    got_slot_addr: Option<usize>,
    veneer_addr: Option<usize>,
    reloc: &object::Relocation,
) -> Result<(), String> {
    let addend = reloc.addend();
    match reloc.flags() {
        RelocationFlags::MachO {
            r_type,
            r_pcrel: _,
            r_length,
        } => {
            #[cfg(target_arch = "aarch64")]
            {
                apply_aarch64_macho(
                    patch_ptr,
                    patch_addr,
                    target_addr,
                    got_slot_addr,
                    veneer_addr,
                    r_type,
                    r_length,
                    addend,
                    reloc.has_implicit_addend(),
                )
            }
            #[cfg(target_arch = "x86_64")]
            {
                apply_x86_64_macho(
                    patch_ptr,
                    patch_addr,
                    target_addr,
                    got_slot_addr,
                    veneer_addr,
                    r_type,
                    r_length,
                    addend,
                    reloc.has_implicit_addend(),
                )
            }
            #[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
            {
                let _ = (
                    r_type,
                    r_length,
                    addend,
                    patch_ptr,
                    patch_addr,
                    target_addr,
                    got_slot_addr,
                    veneer_addr,
                );
                Err("unsupported Mach-O architecture".into())
            }
        }
        RelocationFlags::Elf { r_type } => {
            #[cfg(target_arch = "aarch64")]
            {
                apply_aarch64_elf(
                    patch_ptr,
                    patch_addr,
                    target_addr,
                    got_slot_addr,
                    veneer_addr,
                    r_type,
                    addend,
                )
            }
            #[cfg(target_arch = "x86_64")]
            {
                apply_x86_64_elf(
                    patch_ptr,
                    patch_addr,
                    target_addr,
                    got_slot_addr,
                    veneer_addr,
                    r_type,
                    addend,
                )
            }
            #[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
            {
                let _ = (
                    r_type,
                    addend,
                    patch_ptr,
                    patch_addr,
                    target_addr,
                    got_slot_addr,
                    veneer_addr,
                );
                Err("unsupported ELF architecture".into())
            }
        }
        other => Err(format!("unsupported relocation flags: {other:?}")),
    }
}

#[cfg(target_arch = "aarch64")]
#[allow(clippy::too_many_arguments)]
fn apply_aarch64_macho(
    patch_ptr: *mut u8,
    patch_addr: usize,
    target_addr: usize,
    got_slot_addr: Option<usize>,
    veneer_addr: Option<usize>,
    r_type: u8,
    r_length: u8,
    addend: i64,
    has_implicit: bool,
) -> Result<(), String> {
    use object::macho::*;
    match r_type {
        ARM64_RELOC_BRANCH26 => {
            let dest = veneer_addr.unwrap_or(target_addr);
            patch_aarch64_branch26(patch_ptr, patch_addr, dest, addend)
        }
        ARM64_RELOC_PAGE21 => patch_aarch64_adrp(patch_ptr, patch_addr, target_addr, addend),
        ARM64_RELOC_PAGEOFF12 => patch_aarch64_pageoff12(patch_ptr, target_addr, addend),
        ARM64_RELOC_GOT_LOAD_PAGE21 => {
            let slot = got_slot_addr.ok_or("missing GOT slot for PAGE21")?;
            patch_aarch64_adrp(patch_ptr, patch_addr, slot, 0)
        }
        ARM64_RELOC_GOT_LOAD_PAGEOFF12 => {
            let slot = got_slot_addr.ok_or("missing GOT slot for PAGEOFF12")?;
            patch_aarch64_pageoff12(patch_ptr, slot, 0)
        }
        ARM64_RELOC_POINTER_TO_GOT => {
            let slot = got_slot_addr.ok_or("missing GOT slot for POINTER_TO_GOT")?;
            let delta = (slot as i64) - (patch_addr as i64);
            let value = i32::try_from(delta).map_err(|_| "POINTER_TO_GOT out of range")?;
            unsafe { patch_ptr.cast::<i32>().write_unaligned(value) };
            Ok(())
        }
        ARM64_RELOC_UNSIGNED => {
            if r_length != 3 {
                return Err(format!(
                    "unsupported ARM64_RELOC_UNSIGNED length {r_length}"
                ));
            }
            let implicit = if has_implicit {
                unsafe { patch_ptr.cast::<i64>().read_unaligned() }
            } else {
                0
            };
            let value = (target_addr as i64)
                .wrapping_add(implicit)
                .wrapping_add(addend) as u64;
            unsafe { patch_ptr.cast::<u64>().write_unaligned(value) };
            Ok(())
        }
        other => Err(format!("unsupported Mach-O ARM64 relocation type {other}")),
    }
}

#[cfg(target_arch = "aarch64")]
fn apply_aarch64_elf(
    patch_ptr: *mut u8,
    patch_addr: usize,
    target_addr: usize,
    got_slot_addr: Option<usize>,
    veneer_addr: Option<usize>,
    r_type: u32,
    addend: i64,
) -> Result<(), String> {
    use object::elf::*;
    match r_type {
        R_AARCH64_CALL26 | R_AARCH64_JUMP26 => {
            let dest = veneer_addr.unwrap_or(target_addr);
            patch_aarch64_branch26(patch_ptr, patch_addr, dest, addend)
        }
        R_AARCH64_ADR_PREL_PG_HI21 => {
            patch_aarch64_adrp(patch_ptr, patch_addr, target_addr, addend)
        }
        R_AARCH64_ADD_ABS_LO12_NC
        | R_AARCH64_LDST8_ABS_LO12_NC
        | R_AARCH64_LDST16_ABS_LO12_NC
        | R_AARCH64_LDST32_ABS_LO12_NC
        | R_AARCH64_LDST64_ABS_LO12_NC
        | R_AARCH64_LDST128_ABS_LO12_NC => patch_aarch64_pageoff12(patch_ptr, target_addr, addend),
        R_AARCH64_ADR_GOT_PAGE => {
            let slot = got_slot_addr.ok_or("missing GOT slot for R_AARCH64_ADR_GOT_PAGE")?;
            patch_aarch64_adrp(patch_ptr, patch_addr, slot, 0)
        }
        R_AARCH64_LD64_GOT_LO12_NC => {
            let slot = got_slot_addr.ok_or("missing GOT slot for R_AARCH64_LD64_GOT_LO12_NC")?;
            patch_aarch64_pageoff12(patch_ptr, slot, 0)
        }
        R_AARCH64_ABS64 => {
            let value = (target_addr as i64).wrapping_add(addend) as u64;
            unsafe { patch_ptr.cast::<u64>().write_unaligned(value) };
            Ok(())
        }
        R_AARCH64_PREL32 => {
            let delta = (target_addr as i64)
                .wrapping_add(addend)
                .wrapping_sub(patch_addr as i64);
            let value = i32::try_from(delta).map_err(|_| "R_AARCH64_PREL32 out of range")?;
            unsafe { patch_ptr.cast::<i32>().write_unaligned(value) };
            Ok(())
        }
        R_AARCH64_PREL64 => {
            let delta = (target_addr as i64)
                .wrapping_add(addend)
                .wrapping_sub(patch_addr as i64);
            unsafe { patch_ptr.cast::<i64>().write_unaligned(delta) };
            Ok(())
        }
        other => Err(format!("unsupported ELF AArch64 relocation type {other}")),
    }
}

#[cfg(target_arch = "aarch64")]
fn patch_aarch64_branch26(
    patch_ptr: *mut u8,
    patch_addr: usize,
    target_addr: usize,
    addend: i64,
) -> Result<(), String> {
    let dest = (target_addr as i64).wrapping_add(addend);
    let delta = dest.wrapping_sub(patch_addr as i64);
    if (delta & 3) != 0 || !(-(1 << 27)..(1 << 27)).contains(&delta) {
        return Err("AArch64 branch26 relocation out of range".into());
    }
    let imm26 = ((delta >> 2) as u32) & 0x03FF_FFFF;
    let insn = unsafe { patch_ptr.cast::<u32>().read_unaligned() };
    let patched = (insn & 0xFC00_0000) | imm26;
    unsafe { patch_ptr.cast::<u32>().write_unaligned(patched) };
    Ok(())
}

#[cfg(target_arch = "aarch64")]
fn patch_aarch64_adrp(
    patch_ptr: *mut u8,
    patch_addr: usize,
    target_addr: usize,
    addend: i64,
) -> Result<(), String> {
    let dest = (target_addr as i64).wrapping_add(addend);
    let target_page = dest & !0xFFF;
    let pc_page = (patch_addr as i64) & !0xFFF;
    let delta_pages = (target_page - pc_page) >> 12;
    if !(-(1 << 20)..(1 << 20)).contains(&delta_pages) {
        return Err("AArch64 ADRP relocation out of range".into());
    }
    let immlo = (delta_pages as u32) & 0x3;
    let immhi = ((delta_pages >> 2) as u32) & 0x7_FFFF;
    let insn = unsafe { patch_ptr.cast::<u32>().read_unaligned() };
    let patched = (insn & 0x9F00_001F) | (immlo << 29) | (immhi << 5);
    unsafe { patch_ptr.cast::<u32>().write_unaligned(patched) };
    Ok(())
}

#[cfg(target_arch = "aarch64")]
fn patch_aarch64_pageoff12(
    patch_ptr: *mut u8,
    target_addr: usize,
    addend: i64,
) -> Result<(), String> {
    let dest = (target_addr as i64).wrapping_add(addend) as u64;
    let page_off = (dest & 0xFFF) as u32;
    let insn = unsafe { patch_ptr.cast::<u32>().read_unaligned() };
    let shift = if (insn & 0x1F00_0000) == 0x1100_0000 {
        0u32
    } else if (insn & 0x3B00_0000) == 0x3900_0000 {
        let size = (insn >> 30) & 0x3;
        if size == 0 && (insn & 0x0480_0000) == 0x0480_0000 {
            4u32
        } else {
            size
        }
    } else {
        return Err(format!(
            "unsupported AArch64 PAGEOFF12 instruction {insn:#010x}"
        ));
    };
    if (page_off & ((1u32 << shift) - 1)) != 0 {
        return Err("unaligned AArch64 PAGEOFF12 target".into());
    }
    let imm12 = (page_off >> shift) & 0xFFF;
    let patched = (insn & 0xFFC0_03FF) | (imm12 << 10);
    unsafe { patch_ptr.cast::<u32>().write_unaligned(patched) };
    Ok(())
}

#[cfg(target_arch = "x86_64")]
fn apply_x86_64_elf(
    patch_ptr: *mut u8,
    patch_addr: usize,
    target_addr: usize,
    got_slot_addr: Option<usize>,
    veneer_addr: Option<usize>,
    r_type: u32,
    addend: i64,
) -> Result<(), String> {
    use object::elf::*;
    match r_type {
        R_X86_64_64 => {
            let value = (target_addr as i64).wrapping_add(addend) as u64;
            unsafe { patch_ptr.cast::<u64>().write_unaligned(value) };
            Ok(())
        }
        R_X86_64_PC32 | R_X86_64_PLT32 => {
            let dest = veneer_addr.unwrap_or(target_addr);
            let delta = (dest as i64)
                .wrapping_add(addend)
                .wrapping_sub(patch_addr as i64);
            let value = i32::try_from(delta).map_err(|_| "x86_64 PC32 relocation out of range")?;
            unsafe { patch_ptr.cast::<i32>().write_unaligned(value) };
            Ok(())
        }
        R_X86_64_GOTPCREL | R_X86_64_GOTPCRELX | R_X86_64_REX_GOTPCRELX => {
            let slot = got_slot_addr.ok_or("missing GOT slot for x86_64 GOTPCREL")?;
            let delta = (slot as i64)
                .wrapping_add(addend)
                .wrapping_sub(patch_addr as i64);
            let value = i32::try_from(delta).map_err(|_| "x86_64 GOTPCREL out of range")?;
            unsafe { patch_ptr.cast::<i32>().write_unaligned(value) };
            Ok(())
        }
        other => Err(format!("unsupported ELF x86_64 relocation type {other}")),
    }
}

#[cfg(target_arch = "x86_64")]
#[allow(clippy::too_many_arguments)]
fn apply_x86_64_macho(
    patch_ptr: *mut u8,
    patch_addr: usize,
    target_addr: usize,
    got_slot_addr: Option<usize>,
    veneer_addr: Option<usize>,
    r_type: u8,
    r_length: u8,
    addend: i64,
    has_implicit: bool,
) -> Result<(), String> {
    use object::macho::*;
    match r_type {
        X86_64_RELOC_UNSIGNED => {
            if r_length != 3 {
                return Err(format!(
                    "unsupported X86_64_RELOC_UNSIGNED length {r_length}"
                ));
            }
            let implicit = if has_implicit {
                unsafe { patch_ptr.cast::<i64>().read_unaligned() }
            } else {
                0
            };
            let value = (target_addr as i64)
                .wrapping_add(implicit)
                .wrapping_add(addend) as u64;
            unsafe { patch_ptr.cast::<u64>().write_unaligned(value) };
            Ok(())
        }
        X86_64_RELOC_BRANCH
        | X86_64_RELOC_SIGNED
        | X86_64_RELOC_SIGNED_1
        | X86_64_RELOC_SIGNED_2
        | X86_64_RELOC_SIGNED_4 => {
            let dest = if r_type == X86_64_RELOC_BRANCH {
                veneer_addr.unwrap_or(target_addr)
            } else {
                target_addr
            };
            let implicit = if has_implicit {
                i64::from(unsafe { patch_ptr.cast::<i32>().read_unaligned() })
            } else {
                0
            };
            let extra_rip = match r_type {
                X86_64_RELOC_SIGNED_1 => 1i64,
                X86_64_RELOC_SIGNED_2 => 2i64,
                X86_64_RELOC_SIGNED_4 => 4i64,
                _ => 0i64,
            };
            let delta = (dest as i64)
                .wrapping_add(implicit)
                .wrapping_add(addend)
                .wrapping_sub((patch_addr as i64) + 4 + extra_rip);
            let value = i32::try_from(delta).map_err(|_| "Mach-O x86_64 PC32 out of range")?;
            unsafe { patch_ptr.cast::<i32>().write_unaligned(value) };
            Ok(())
        }
        X86_64_RELOC_GOT_LOAD | X86_64_RELOC_GOT => {
            let slot = got_slot_addr.ok_or("missing GOT slot for Mach-O x86_64 GOT")?;
            // These are PC32-relative references into the GOT: like the SIGNED
            // family, the implicit addend in the displacement field is part of
            // the relocation result and must not be silently dropped.
            let implicit = if has_implicit {
                i64::from(unsafe { patch_ptr.cast::<i32>().read_unaligned() })
            } else {
                0
            };
            let delta = (slot as i64)
                .wrapping_add(implicit)
                .wrapping_add(addend)
                .wrapping_sub((patch_addr as i64) + 4);
            let value = i32::try_from(delta).map_err(|_| "Mach-O x86_64 GOT out of range")?;
            unsafe { patch_ptr.cast::<i32>().write_unaligned(value) };
            Ok(())
        }
        other => Err(format!("unsupported Mach-O x86_64 relocation type {other}")),
    }
}

#[cfg(test)]
mod tests {
    use super::patch_width;
    use object::RelocationFlags;

    #[cfg(target_arch = "aarch64")]
    #[test]
    fn aarch64_elf_relocation_widths_follow_the_patched_word() {
        use object::elf::*;

        for r_type in [
            R_AARCH64_CALL26,
            R_AARCH64_JUMP26,
            R_AARCH64_ADR_PREL_PG_HI21,
            R_AARCH64_ADD_ABS_LO12_NC,
            R_AARCH64_LDST64_ABS_LO12_NC,
            R_AARCH64_ADR_GOT_PAGE,
            R_AARCH64_LD64_GOT_LO12_NC,
            R_AARCH64_PREL32,
        ] {
            assert_eq!(
                patch_width(RelocationFlags::Elf { r_type }).unwrap(),
                4,
                "relocation type {r_type}"
            );
        }
        for r_type in [R_AARCH64_ABS64, R_AARCH64_PREL64] {
            assert_eq!(
                patch_width(RelocationFlags::Elf { r_type }).unwrap(),
                8,
                "relocation type {r_type}"
            );
        }
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn x86_64_elf_relocation_widths_follow_the_patched_word() {
        use object::elf::*;

        for r_type in [
            R_X86_64_PC32,
            R_X86_64_PLT32,
            R_X86_64_GOTPCREL,
            R_X86_64_GOTPCRELX,
            R_X86_64_REX_GOTPCRELX,
        ] {
            assert_eq!(
                patch_width(RelocationFlags::Elf { r_type }).unwrap(),
                4,
                "relocation type {r_type}"
            );
        }
        assert_eq!(
            patch_width(RelocationFlags::Elf {
                r_type: R_X86_64_64
            })
            .unwrap(),
            8
        );
    }
}
