use object::{Architecture, BinaryFormat, Object, ObjectKind};

pub(super) fn validate_object_header(obj: &object::File<'_>) -> Result<(), String> {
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
