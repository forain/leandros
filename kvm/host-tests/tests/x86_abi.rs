// x86 UAPI struct sizes/offsets vs the system <asm/kvm.h> (compiled with the host C compiler), and
// the SVM exit codes vs <asm/svm.h>. Skipped (with a message) when the headers or cc are missing.
use kvm::x86::abi::*;
use kvm::x86::vmcb::exit;
use std::io::Write;
use std::mem::{offset_of, size_of};
use std::process::Command;

fn c_values(exprs: &[&str]) -> Option<Vec<u64>> {
    if !std::path::Path::new("/usr/include/asm/kvm.h").exists() { return None; }
    let dir = std::env::temp_dir().join(format!("x86abi-{}", std::process::id()));
    std::fs::create_dir_all(&dir).ok()?;
    let src = dir.join("p.c");
    let mut f = std::fs::File::create(&src).ok()?;
    writeln!(f, "#include <stddef.h>\n#include <stdio.h>\n#include <linux/kvm.h>\nint main(void){{").ok()?;
    for e in exprs { writeln!(f, "printf(\"%lu\\n\", (unsigned long)({e}));").ok()?; }
    writeln!(f, "return 0;}}").ok()?;
    drop(f);
    let exe = dir.join("p");
    let st = Command::new("cc").arg(&src).arg("-o").arg(&exe).status().ok()?;
    if !st.success() { return None; }
    let out = Command::new(&exe).output().ok()?;
    let v = String::from_utf8(out.stdout).ok()?.lines().map(|l| l.parse().unwrap()).collect();
    let _ = std::fs::remove_dir_all(&dir);
    Some(v)
}

#[test]
fn struct_layout_matches_system_header() {
    let cases: Vec<(&str, usize)> = vec![
        ("sizeof(struct kvm_regs)", size_of::<KvmRegs>()),
        ("sizeof(struct kvm_segment)", size_of::<KvmSegment>()),
        ("sizeof(struct kvm_dtable)", size_of::<KvmDtable>()),
        ("sizeof(struct kvm_sregs)", size_of::<KvmSregs>()),
        ("offsetof(struct kvm_sregs, cr0)", offset_of!(KvmSregs, cr0)),
        ("offsetof(struct kvm_sregs, efer)", offset_of!(KvmSregs, efer)),
        ("offsetof(struct kvm_sregs, interrupt_bitmap)", offset_of!(KvmSregs, interrupt_bitmap)),
        ("sizeof(struct kvm_fpu)", size_of::<KvmFpu>()),
        ("offsetof(struct kvm_fpu, mxcsr)", offset_of!(KvmFpu, mxcsr)),
        ("sizeof(struct kvm_msr_entry)", size_of::<KvmMsrEntry>()),
        ("sizeof(struct kvm_cpuid_entry2)", size_of::<KvmCpuidEntry2>()),
        ("sizeof(struct kvm_vcpu_events)", size_of::<KvmVcpuEvents>()),
        ("offsetof(struct kvm_vcpu_events, sipi_vector)", offset_of!(KvmVcpuEvents, sipi_vector)),
        ("offsetof(struct kvm_vcpu_events, smi)", offset_of!(KvmVcpuEvents, smi)),
        ("offsetof(struct kvm_vcpu_events, triple_fault)", offset_of!(KvmVcpuEvents, triple_fault_pending)),
        ("offsetof(struct kvm_vcpu_events, exception_has_payload)", offset_of!(KvmVcpuEvents, exception_has_payload)),
        ("offsetof(struct kvm_vcpu_events, exception_payload)", offset_of!(KvmVcpuEvents, exception_payload)),
        ("sizeof(struct kvm_debugregs)", size_of::<KvmDebugregs>()),
        ("sizeof(struct kvm_xcrs)", size_of::<KvmXcrs>()),
        ("sizeof(struct kvm_xsave)", size_of::<KvmXsave>()),
        ("sizeof(struct kvm_lapic_state)", size_of::<KvmLapicState>()),
        ("sizeof(struct kvm_clock_data)", size_of::<KvmClockData>()),
    ];
    let exprs: Vec<&str> = cases.iter().map(|c| c.0).collect();
    let Some(vals) = c_values(&exprs) else { eprintln!("SKIP: no cc or <asm/kvm.h>"); return; };
    for ((name, ours), theirs) in cases.iter().zip(vals) {
        assert_eq!(*ours as u64, theirs, "{name}");
    }
}

#[test]
fn exit_codes_match_asm_svm_h() {
    let Ok(h) = std::fs::read_to_string("/usr/include/asm/svm.h") else { eprintln!("SKIP: no <asm/svm.h>"); return; };
    let ours: &[(&str, u64)] = &[
        ("SVM_EXIT_READ_CR0", exit::READ_CR0), ("SVM_EXIT_WRITE_CR0", exit::WRITE_CR0),
        ("SVM_EXIT_READ_DR0", exit::READ_DR0), ("SVM_EXIT_WRITE_DR0", exit::WRITE_DR0),
        ("SVM_EXIT_EXCP_BASE", exit::EXCP_BASE), ("SVM_EXIT_INTR", exit::INTR), ("SVM_EXIT_NMI", exit::NMI),
        ("SVM_EXIT_SMI", exit::SMI), ("SVM_EXIT_INIT", exit::INIT), ("SVM_EXIT_VINTR", exit::VINTR),
        ("SVM_EXIT_CR0_SEL_WRITE", exit::CR0_SEL_WRITE), ("SVM_EXIT_IDTR_READ", exit::IDTR_READ),
        ("SVM_EXIT_TR_WRITE", exit::TR_WRITE), ("SVM_EXIT_RDTSC", exit::RDTSC), ("SVM_EXIT_RDPMC", exit::RDPMC),
        ("SVM_EXIT_PUSHF", exit::PUSHF), ("SVM_EXIT_POPF", exit::POPF), ("SVM_EXIT_CPUID", exit::CPUID),
        ("SVM_EXIT_RSM", exit::RSM), ("SVM_EXIT_IRET", exit::IRET), ("SVM_EXIT_SWINT", exit::SWINT),
        ("SVM_EXIT_INVD", exit::INVD), ("SVM_EXIT_PAUSE", exit::PAUSE), ("SVM_EXIT_HLT", exit::HLT),
        ("SVM_EXIT_INVLPG", exit::INVLPG), ("SVM_EXIT_INVLPGA", exit::INVLPGA), ("SVM_EXIT_IOIO", exit::IOIO),
        ("SVM_EXIT_MSR", exit::MSR), ("SVM_EXIT_TASK_SWITCH", exit::TASK_SWITCH),
        ("SVM_EXIT_FERR_FREEZE", exit::FERR_FREEZE), ("SVM_EXIT_SHUTDOWN", exit::SHUTDOWN),
        ("SVM_EXIT_VMRUN", exit::VMRUN), ("SVM_EXIT_VMMCALL", exit::VMMCALL), ("SVM_EXIT_VMLOAD", exit::VMLOAD),
        ("SVM_EXIT_VMSAVE", exit::VMSAVE), ("SVM_EXIT_STGI", exit::STGI), ("SVM_EXIT_CLGI", exit::CLGI),
        ("SVM_EXIT_SKINIT", exit::SKINIT), ("SVM_EXIT_RDTSCP", exit::RDTSCP), ("SVM_EXIT_ICEBP", exit::ICEBP),
        ("SVM_EXIT_WBINVD", exit::WBINVD), ("SVM_EXIT_MONITOR", exit::MONITOR), ("SVM_EXIT_MWAIT", exit::MWAIT),
        ("SVM_EXIT_MWAIT_COND", exit::MWAIT_COND), ("SVM_EXIT_XSETBV", exit::XSETBV), ("SVM_EXIT_RDPRU", exit::RDPRU),
        ("SVM_EXIT_EFER_WRITE_TRAP", exit::EFER_WRITE_TRAP), ("SVM_EXIT_CR0_WRITE_TRAP", exit::CR_WRITE_TRAP_BASE),
        ("SVM_EXIT_INVPCID", exit::INVPCID), ("SVM_EXIT_BUS_LOCK", exit::BUS_LOCK), ("SVM_EXIT_IDLE_HLT", exit::IDLE_HLT),
        ("SVM_EXIT_NPF", exit::NPF), ("SVM_EXIT_AVIC_INCOMPLETE_IPI", exit::AVIC_INCOMPLETE_IPI),
        ("SVM_EXIT_AVIC_UNACCELERATED_ACCESS", exit::AVIC_UNACCELERATED_ACCESS), ("SVM_EXIT_VMGEXIT", exit::VMGEXIT),
    ];
    let mut checked = 0;
    for (name, val) in ours {
        let line = h.lines().find(|l| {
            let mut t = l.split_whitespace();
            t.next() == Some("#define") && t.next() == Some(name)
        });
        let Some(line) = line else { continue };
        let v = line.split_whitespace().nth(2).unwrap();
        let v = u64::from_str_radix(v.trim_start_matches("0x"), 16).unwrap();
        assert_eq!(*val, v, "{name}");
        checked += 1;
    }
    assert!(checked >= 40, "only {checked} codes found in the header");
}
