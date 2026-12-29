//! Cores on which `TLBI ...IS; DSB ISH` may complete before every access that used the old translation has: a second
//! TLBI + DSB is needed after the first (Linux `ARM64_WORKAROUND_REPEAT_TLBI_SYNC`, arch/arm64/kernel/cpu_errata.c).
//! The users are in arch/aarch64/src/tlbi.rs.
//! And cores on which user page tables cannot be told apart by ASID ([`no_asid`], for arch/aarch64/src/userroot.rs).

/// `MIDR_EL1 & mask == val`, and variant:revision (one hex digit each) within `lo..=hi`.
struct Entry { mask: u32, val: u32, lo: u8, hi: u8, erratum: &'static str }

/// Implementer and part number.
const PART: u32 = 0xFF00_FFF0;
const fn all(implementer: u32, part: u32, erratum: &'static str) -> Entry {
    revs(implementer, part, 0x00, 0xFF, erratum)
}
const fn revs(implementer: u32, part: u32, lo: u8, hi: u8, erratum: &'static str) -> Entry {
    Entry { mask: PART, val: implementer << 24 | part << 4, lo, hi, erratum }
}

const ARM: u32 = 0x41;
const CAVIUM: u32 = 0x43;
const NVIDIA: u32 = 0x4E;
const QCOM: u32 = 0x51;
const MICROSOFT: u32 = 0x6D;

const TABLE: &[Entry] = &[
    // r0p0..r3p0 also have 1286807, with the same remedy.
    all(ARM, 0xD0B, "4193800"), // Cortex-A76 (Pi 5: r4p1)
    all(ARM, 0xD0C, "4193800"), // Neoverse N1 (Graviton 2)
    all(ARM, 0xD0D, "4193798"), // Cortex-A77
    all(ARM, 0xD0E, "4193801"), // Cortex-A76AE
    all(ARM, 0xD40, "4193790"), // Neoverse V1 (Graviton 3)
    all(ARM, 0xD41, "4193791"), // Cortex-A78
    all(ARM, 0xD42, "4193793"), // Cortex-A78AE
    all(ARM, 0xD44, "4193791"), // Cortex-X1
    all(ARM, 0xD47, "4193788"), // Cortex-A710
    all(ARM, 0xD48, "4193788"), // Cortex-X2
    all(ARM, 0xD49, "4193789"), // Neoverse N2
    all(ARM, 0xD4B, "4193794"), // Cortex-A78C
    all(ARM, 0xD4C, "4193792"), // Cortex-X1C
    all(ARM, 0xD4E, "4193786"), // Cortex-X3
    all(ARM, 0xD4F, "4193787"), // Neoverse V2 (Graviton 4)
    all(ARM, 0xD82, "4118414"), // Cortex-X4
    all(ARM, 0xD83, "4193784"), // Neoverse V3AE
    all(ARM, 0xD84, "4193784"), // Neoverse V3
    all(ARM, 0xD85, "4193781"), // Cortex-X925
    all(ARM, 0xD8C, "4193780"), // C1-Ultra
    all(ARM, 0xD90, "4193780"), // C1-Premium
    all(NVIDIA, 0x010, "T410-OLY-1029"), // Olympus
    all(MICROSOFT, 0xD49, "4193789"), // Cobalt 100
    all(ARM, 0xD05, "2441007"), // Cortex-A55
    revs(ARM, 0xD46, 0x00, 0x11, "2441009"), // Cortex-A510, fixed in r1p2
    revs(QCOM, 0x804, 0xCE, 0xFE, "1286807"), // Kryo 4xx Gold
    revs(QCOM, 0x800, 0x00, 0x00, "E1009"), // Falkor v1
    Entry { mask: 0xFF00_F000, val: QCOM << 24 | 0x200 << 4, lo: 0x00, hi: 0xFF, erratum: "E1009" }, // Kryo 2xx
];

/// `TTBR0_EL1` with an ASID can go wrong here (Linux arch/arm64/kernel/cpu_errata.c).
const NO_ASID: &[Entry] = &[
    // A new ASID may be used with the table of the old one.
    revs(QCOM, 0x800, 0x00, 0x00, "E1003"), // Falkor v1
    Entry { mask: 0xFF00_F000, val: QCOM << 24 | 0x200 << 4, lo: 0x00, hi: 0xFF, erratum: "E1003" }, // Kryo 2xx
    // The instruction cache may keep lines of another ASID, or lose its own, with non-global entries.
    revs(CAVIUM, 0x0A1, 0x00, 0x11, "27456"), // ThunderX
    revs(CAVIUM, 0x0A2, 0x00, 0x00, "27456"), // ThunderX 81xx
];

fn find(table: &[Entry], midr: u64) -> Option<&'static str> {
    let m = midr as u32;
    let rv = ((m >> 16) & 0xF0) as u8 | (m & 0xF) as u8;
    table.iter().find(|e| m & e.mask == e.val && (e.lo..=e.hi).contains(&rv)).map(|e| e.erratum)
}

/// Why the CPU with this `MIDR_EL1` and `CTR_EL0` must not use ASIDs for user page tables, if it must not.
pub fn no_asid(midr: u64, ctr: u64) -> Option<&'static str> {
    // L1Ip 0b01: instruction cache lines are tagged with the ASID, and nothing here flushes them when it changes its meaning.
    if (ctr >> 14) & 0b11 == 0b01 { return Some("instruction cache tagged by ASID"); }
    find(NO_ASID, midr)
}

/// The erratum that makes the CPU with this `MIDR_EL1` need the second TLBI + DSB, if any.
pub fn repeat_tlbi(midr: u64) -> Option<&'static str> {
    find(TABLE, midr)
}
