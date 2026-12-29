#[cfg(any(target_arch = "x86_64", test))]
pub(crate) const AUDIT_ARCH_X86_64: u32 = 0xc000_003e;
#[cfg(any(target_arch = "aarch64", test))]
pub(crate) const AUDIT_ARCH_AARCH64: u32 = 0xc000_00b7;

const BPF_LD_W_ABS: u16 = 0x20;
const BPF_JMP_JEQ_K: u16 = 0x15;
const BPF_RET_K: u16 = 0x06;

const SECCOMP_DATA_NR_OFFSET: u32 = 0;
const SECCOMP_DATA_ARCH_OFFSET: u32 = 4;

pub(crate) const SECCOMP_RET_KILL_PROCESS: u32 = 0x8000_0000;
pub(crate) const SECCOMP_RET_ERRNO_EPERM: u32 = 0x0005_0001;
pub(crate) const SECCOMP_RET_ALLOW: u32 = 0x7fff_0000;

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct BpfInsn {
    pub code: u16,
    pub jt: u8,
    pub jf: u8,
    pub k: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SeccompArch {
    #[cfg(any(target_arch = "x86_64", test))]
    X86_64,
    #[cfg(any(target_arch = "aarch64", test))]
    Aarch64,
}

impl SeccompArch {
    pub(crate) fn audit_arch(self) -> u32 {
        match self {
            #[cfg(any(target_arch = "x86_64", test))]
            Self::X86_64 => AUDIT_ARCH_X86_64,
            #[cfg(any(target_arch = "aarch64", test))]
            Self::Aarch64 => AUDIT_ARCH_AARCH64,
        }
    }
}

#[cfg(any(target_arch = "x86_64", test))]
const X86_64_ALLOWED: &[u32] = &[
    0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 24, 25, 28, 32,
    33, 35, 39, 60, 63, 72, 74, 75, 77, 79, 80, 82, 83, 84, 87, 89, 95, 97, 102, 104, 107, 108,
    131, 158, 186, 202, 204, 217, 218, 219, 228, 230, 231, 234, 257, 258, 262, 263, 264, 267, 269,
    271, 273, 292, 293, 302, 316, 318, 332, 439,
];

#[cfg(any(target_arch = "x86_64", test))]
const X86_64_DENIED_EPERM: &[u32] = &[
    41, 42, 43, 44, 45, 46, 47, 48, 49, 50, 51, 52, 53, 54, 55, 56, 57, 58, 59, 288, 299, 307, 322,
    435,
];

#[cfg(any(target_arch = "aarch64", test))]
const AARCH64_ALLOWED: &[u32] = &[
    17, 23, 24, 25, 29, 34, 35, 38, 46, 48, 49, 56, 57, 59, 61, 62, 63, 64, 65, 66, 67, 68, 73, 78,
    79, 80, 82, 83, 93, 94, 96, 98, 99, 101, 113, 115, 123, 124, 128, 131, 132, 134, 135, 139, 160,
    166, 172, 174, 175, 176, 177, 178, 214, 215, 216, 222, 226, 233, 261, 276, 278, 291, 439,
];

#[cfg(any(target_arch = "aarch64", test))]
const AARCH64_DENIED_EPERM: &[u32] = &[
    198, 199, 200, 201, 202, 203, 204, 205, 206, 207, 208, 209, 210, 211, 212, 220, 221, 242, 243,
    269, 281, 435,
];

pub(crate) fn build_allowlist_filter(arch: SeccompArch) -> Vec<BpfInsn> {
    let (allowed, denied_eperm) = match arch {
        #[cfg(any(target_arch = "x86_64", test))]
        SeccompArch::X86_64 => (X86_64_ALLOWED, X86_64_DENIED_EPERM),
        #[cfg(any(target_arch = "aarch64", test))]
        SeccompArch::Aarch64 => (AARCH64_ALLOWED, AARCH64_DENIED_EPERM),
    };
    let mut filter = Vec::with_capacity(5 + (allowed.len() + denied_eperm.len()) * 2);
    filter.push(statement(BPF_LD_W_ABS, SECCOMP_DATA_ARCH_OFFSET));
    filter.push(jump(BPF_JMP_JEQ_K, arch.audit_arch(), 1, 0));
    filter.push(statement(BPF_RET_K, SECCOMP_RET_KILL_PROCESS));
    filter.push(statement(BPF_LD_W_ABS, SECCOMP_DATA_NR_OFFSET));
    for &syscall in allowed {
        filter.push(jump(BPF_JMP_JEQ_K, syscall, 0, 1));
        filter.push(statement(BPF_RET_K, SECCOMP_RET_ALLOW));
    }
    for &syscall in denied_eperm {
        filter.push(jump(BPF_JMP_JEQ_K, syscall, 0, 1));
        filter.push(statement(BPF_RET_K, SECCOMP_RET_ERRNO_EPERM));
    }
    filter.push(statement(BPF_RET_K, SECCOMP_RET_KILL_PROCESS));
    filter
}

fn statement(code: u16, k: u32) -> BpfInsn {
    BpfInsn {
        code,
        jt: 0,
        jf: 0,
        k,
    }
}

fn jump(code: u16, k: u32, jt: u8, jf: u8) -> BpfInsn {
    BpfInsn { code, jt, jf, k }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    const MAX_BPF_INSTRUCTIONS: usize = 4096;

    fn evaluate_filter(
        program: &[BpfInsn],
        arch: u32,
        syscall_nr: u32,
    ) -> Result<u32, &'static str> {
        if program.is_empty() || program.len() > MAX_BPF_INSTRUCTIONS {
            return Err("invalid BPF program length");
        }
        let mut pc = 0usize;
        let mut accumulator = 0u32;
        let mut steps = 0usize;
        while pc < program.len() {
            steps += 1;
            if steps > program.len() {
                return Err("BPF program exceeded linear step bound");
            }
            let insn = program[pc];
            match insn.code {
                BPF_LD_W_ABS => {
                    accumulator = match insn.k {
                        SECCOMP_DATA_NR_OFFSET => syscall_nr,
                        SECCOMP_DATA_ARCH_OFFSET => arch,
                        _ => return Err("unsupported seccomp_data load offset"),
                    };
                    pc += 1;
                }
                BPF_JMP_JEQ_K => {
                    let delta = if accumulator == insn.k {
                        usize::from(insn.jt)
                    } else {
                        usize::from(insn.jf)
                    };
                    pc = pc
                        .checked_add(1)
                        .and_then(|next| next.checked_add(delta))
                        .ok_or("BPF jump overflowed")?;
                }
                BPF_RET_K => return Ok(insn.k),
                _ => return Err("unsupported BPF opcode"),
            }
        }
        Err("BPF program fell off the end without returning")
    }

    #[test]
    fn allowlist_tables_are_disjoint_and_bounded() {
        for (allowed, denied) in [
            (X86_64_ALLOWED, X86_64_DENIED_EPERM),
            (AARCH64_ALLOWED, AARCH64_DENIED_EPERM),
        ] {
            let allowed_set: BTreeSet<u32> = allowed.iter().copied().collect();
            let denied_set: BTreeSet<u32> = denied.iter().copied().collect();
            assert_eq!(allowed_set.len(), allowed.len());
            assert_eq!(denied_set.len(), denied.len());
            assert!(allowed_set.is_disjoint(&denied_set));
        }
        assert!(build_allowlist_filter(SeccompArch::X86_64).len() <= MAX_BPF_INSTRUCTIONS);
        assert!(build_allowlist_filter(SeccompArch::Aarch64).len() <= MAX_BPF_INSTRUCTIONS);
    }

    #[test]
    fn x86_64_filter_enforces_strict_allowlist() -> Result<(), &'static str> {
        let filter = build_allowlist_filter(SeccompArch::X86_64);
        assert_eq!(
            evaluate_filter(&filter, AUDIT_ARCH_AARCH64, 0)?,
            SECCOMP_RET_KILL_PROCESS
        );
        assert_eq!(
            evaluate_filter(&filter, AUDIT_ARCH_X86_64, 0x4000_0000)?,
            SECCOMP_RET_KILL_PROCESS
        );
        for killed in [101, 165, 272, 308, 321, 323, 425, 434, 444, 445, 446, 999] {
            assert_eq!(
                evaluate_filter(&filter, AUDIT_ARCH_X86_64, killed)?,
                SECCOMP_RET_KILL_PROCESS,
                "x86_64 syscall {killed} must be killed"
            );
        }
        for eperm in [
            41, 42, 43, 44, 45, 46, 47, 48, 49, 50, 51, 52, 53, 54, 55, 56, 57, 58, 59, 288, 299,
            307, 322, 435,
        ] {
            assert_eq!(
                evaluate_filter(&filter, AUDIT_ARCH_X86_64, eperm)?,
                SECCOMP_RET_ERRNO_EPERM,
                "x86_64 syscall {eperm} must return EPERM"
            );
        }
        for allowed in [
            0, 1, 3, 5, 8, 9, 10, 11, 12, 13, 14, 15, 60, 202, 228, 231, 257, 262, 316, 318, 332,
        ] {
            assert_eq!(
                evaluate_filter(&filter, AUDIT_ARCH_X86_64, allowed)?,
                SECCOMP_RET_ALLOW,
                "x86_64 syscall {allowed} must be allowed"
            );
        }
        Ok(())
    }

    #[test]
    fn aarch64_filter_enforces_strict_allowlist() -> Result<(), &'static str> {
        let filter = build_allowlist_filter(SeccompArch::Aarch64);
        assert_eq!(
            evaluate_filter(&filter, AUDIT_ARCH_X86_64, 63)?,
            SECCOMP_RET_KILL_PROCESS
        );
        for killed in [40, 97, 117, 268, 280, 282, 425, 434, 444, 445, 446, 999] {
            assert_eq!(
                evaluate_filter(&filter, AUDIT_ARCH_AARCH64, killed)?,
                SECCOMP_RET_KILL_PROCESS,
                "aarch64 syscall {killed} must be killed"
            );
        }
        for eperm in [
            198, 199, 200, 201, 202, 203, 204, 205, 206, 207, 208, 209, 210, 211, 212, 220, 221,
            242, 243, 269, 281, 435,
        ] {
            assert_eq!(
                evaluate_filter(&filter, AUDIT_ARCH_AARCH64, eperm)?,
                SECCOMP_RET_ERRNO_EPERM,
                "aarch64 syscall {eperm} must return EPERM"
            );
        }
        for allowed in [
            38, 56, 57, 62, 63, 64, 79, 80, 93, 94, 98, 113, 134, 135, 139, 214, 215, 222, 226,
            276, 278, 291,
        ] {
            assert_eq!(
                evaluate_filter(&filter, AUDIT_ARCH_AARCH64, allowed)?,
                SECCOMP_RET_ALLOW,
                "aarch64 syscall {allowed} must be allowed"
            );
        }
        Ok(())
    }
}
