//! SUBMIT_CPU: struct layouts (byte-exact against include/uapi/drm/v3d_drm.h), extension parsing
//! and the byte work of every CPU job type.
use crate::v3d_cpu::*;
use std::collections::HashMap;

fn put32(b: &mut [u8], o: usize, v: u32) { b[o..o + 4].copy_from_slice(&v.to_le_bytes()); }
fn put64(b: &mut [u8], o: usize, v: u64) { b[o..o + 8].copy_from_slice(&v.to_le_bytes()); }
fn get32(b: &[u8], o: usize) -> u32 { u32::from_le_bytes(b[o..o + 4].try_into().unwrap()) }
fn get64(b: &[u8], o: usize) -> u64 { u64::from_le_bytes(b[o..o + 8].try_into().unwrap()) }

/// A fake user address space.
#[derive(Default, Clone)]
struct Mem(HashMap<u64, Vec<u8>>);
impl Mem {
    fn put(&mut self, a: u64, v: Vec<u8>) { self.0.insert(a, v); }
    fn read(&self, a: u64, buf: &mut [u8]) -> bool {
        for (&base, v) in &self.0 {
            if a >= base && a + buf.len() as u64 <= base + v.len() as u64 {
                let o = (a - base) as usize;
                buf.copy_from_slice(&v[o..o + buf.len()]);
                return true;
            }
        }
        false
    }
}
fn u32s(v: &[u32]) -> Vec<u8> { v.iter().flat_map(|x| x.to_le_bytes()).collect() }
fn sems(handles: &[u32]) -> Vec<u8> {
    let mut v = vec![0u8; 32 * handles.len()];
    for (i, &h) in handles.iter().enumerate() { put32(&mut v, i * 32, h); }
    v
}
fn hdr(b: &mut [u8], next: u64, id: u32) { put64(b, 0, next); put32(b, 8, id); }

fn run(a: &SubmitCpuArgs, m: &Mem) -> Result<Parsed, CpuError> { parse(a, &mut |x, buf| m.read(x, buf)) }
fn ext_args(count: u32, ext: u64) -> SubmitCpuArgs {
    SubmitCpuArgs { bo_handles: 0x1000, bo_handle_count: count, flags: SUBMIT_EXTENSION, extensions: ext }
}

fn multisync(next: u64, ins: u64, outs: u64, n_in: u32, n_out: u32, stage: u32) -> Vec<u8> {
    let mut v = vec![0u8; MULTI_SYNC_SIZE];
    hdr(&mut v, next, EXT_MULTI_SYNC);
    put64(&mut v, 16, ins); put64(&mut v, 24, outs);
    put32(&mut v, 32, n_in); put32(&mut v, 36, n_out); put32(&mut v, 40, stage);
    v
}

#[test]
fn struct_sizes_match_uapi() {
    // drm_v3d_submit_cpu is _IOW(.., 24): 0x4018644B in the kernel.
    assert_eq!(SUBMIT_CPU_SIZE, 24);
    let mut b = [0u8; 24];
    put64(&mut b, 0, 0xaabb_ccdd_0000); put32(&mut b, 8, 2); put32(&mut b, 12, 2); put64(&mut b, 16, 0x7000);
    let a = SubmitCpuArgs::parse(&b);
    assert_eq!((a.bo_handles, a.bo_handle_count, a.flags, a.extensions), (0xaabb_ccdd_0000, 2, 2, 0x7000));
    // extension structs: base(16) + fields, 8-byte aligned.
    assert_eq!(MULTI_SYNC_SIZE, 16 + 8 + 8 + 4 * 4);
    assert_eq!(INDIRECT_CSD_SIZE, 16 + 88 + 4 * 6);
    assert_eq!(TIMESTAMP_QUERY_SIZE, 40);
    assert_eq!(RESET_TIMESTAMP_QUERY_SIZE, 16 + 8 + 4 + 4);
    assert_eq!(COPY_TIMESTAMP_QUERY_SIZE, 16 + 4 + 4 + 4 + 4 + 8 + 8);
    assert_eq!(RESET_PERFORMANCE_QUERY_SIZE, 16 + 8 + 4 + 4 + 8);
    assert_eq!(COPY_PERFORMANCE_QUERY_SIZE, 16 + 4 + 4 + 4 + 4 + 4 + 4 + 8 + 8);
}

#[test]
fn flags_without_extension_flag_rejected() {
    let m = Mem::default();
    let a = SubmitCpuArgs { flags: 1, ..Default::default() };
    assert_eq!(run(&a, &m), Err(CpuError::Inval));
    // flags == 0: no extension at all -> "must have a CPU job extension".
    assert_eq!(run(&SubmitCpuArgs::default(), &m), Err(CpuError::Inval));
    // EXTENSION with an empty chain: same.
    assert_eq!(run(&ext_args(0, 0), &m), Err(CpuError::Inval));
}

#[test]
fn timestamp_query_parse() {
    let mut m = Mem::default();
    let mut e = vec![0u8; TIMESTAMP_QUERY_SIZE];
    hdr(&mut e, 0, EXT_TIMESTAMP_QUERY);
    put64(&mut e, 16, 0x2000); put64(&mut e, 24, 0x3000); put32(&mut e, 32, 3);
    m.put(0x100, e);
    m.put(0x2000, u32s(&[0x10, 0x18, 0x20]));
    m.put(0x3000, u32s(&[7, 8, 9]));
    let p = run(&ext_args(1, 0x100), &m).unwrap();
    assert_eq!(p.multisync, None);
    assert_eq!(p.job, CpuJob::TimestampQuery(vec![Query { offset: 0x10, sync: 7 }, Query { offset: 0x18, sync: 8 }, Query { offset: 0x20, sync: 9 }]));
    // wrong BO count for the job type
    assert_eq!(run(&ext_args(2, 0x100), &m), Err(CpuError::Inval));
    assert_eq!(run(&ext_args(0, 0x100), &m), Err(CpuError::Inval));
}

#[test]
fn timestamp_query_pad_and_faults() {
    let mut m = Mem::default();
    let mut e = vec![0u8; TIMESTAMP_QUERY_SIZE];
    hdr(&mut e, 0, EXT_TIMESTAMP_QUERY);
    put64(&mut e, 16, 0x2000); put64(&mut e, 24, 0x3000); put32(&mut e, 32, 1); put32(&mut e, 36, 1);
    m.put(0x100, e.clone());
    assert_eq!(run(&ext_args(1, 0x100), &m), Err(CpuError::Inval), "pad != 0");
    put32(&mut e, 36, 0);
    m.put(0x100, e);
    assert_eq!(run(&ext_args(1, 0x100), &m), Err(CpuError::Fault), "offsets unreadable");
    m.put(0x2000, u32s(&[0]));
    assert_eq!(run(&ext_args(1, 0x100), &m), Err(CpuError::Fault), "syncs unreadable");
    assert_eq!(run(&ext_args(1, 0x999), &m), Err(CpuError::Fault), "extension unreadable");
}

#[test]
fn reset_timestamp_offsets_are_8_apart() {
    let mut m = Mem::default();
    let mut e = vec![0u8; RESET_TIMESTAMP_QUERY_SIZE];
    hdr(&mut e, 0, EXT_RESET_TIMESTAMP_QUERY);
    put64(&mut e, 16, 0x3000); put32(&mut e, 24, 0x40); put32(&mut e, 28, 3);
    m.put(0x100, e);
    m.put(0x3000, u32s(&[4, 5, 6]));
    let p = run(&ext_args(1, 0x100), &m).unwrap();
    assert_eq!(p.job, CpuJob::ResetTimestampQuery(vec![Query { offset: 0x40, sync: 4 }, Query { offset: 0x48, sync: 5 }, Query { offset: 0x50, sync: 6 }]));
}

#[test]
fn copy_timestamp_parse() {
    let mut m = Mem::default();
    let mut e = vec![0u8; COPY_TIMESTAMP_QUERY_SIZE];
    hdr(&mut e, 0, EXT_COPY_TIMESTAMP_QUERY);
    e[16] = 1; e[17] = 0; e[18] = 1; e[19] = 0;
    put32(&mut e, 20, 0x100); put32(&mut e, 24, 0x20); put32(&mut e, 28, 2);
    put64(&mut e, 32, 0x2000); put64(&mut e, 40, 0x3000);
    m.put(0x100, e.clone());
    m.put(0x2000, u32s(&[0, 8]));
    m.put(0x3000, u32s(&[11, 12]));
    let p = run(&ext_args(2, 0x100), &m).unwrap();
    assert_eq!(p.job, CpuJob::CopyTimestampQuery {
        copy: CopyInfo { do_64bit: true, do_partial: false, availability_bit: true, offset: 0x100, stride: 0x20 },
        queries: vec![Query { offset: 0, sync: 11 }, Query { offset: 8, sync: 12 }],
    });
    assert_eq!(run(&ext_args(1, 0x100), &m), Err(CpuError::Inval), "needs 2 BOs");
    e[19] = 1;
    m.put(0x100, e);
    assert_eq!(run(&ext_args(2, 0x100), &m), Err(CpuError::Inval), "pad");
}

#[test]
fn performance_query_parse() {
    let mut m = Mem::default();
    // reset: 2 queries, 2 perfmons each
    let mut e = vec![0u8; RESET_PERFORMANCE_QUERY_SIZE];
    hdr(&mut e, 0, EXT_RESET_PERFORMANCE_QUERY);
    put64(&mut e, 16, 0x3000); put32(&mut e, 24, 2); put32(&mut e, 28, 2); put64(&mut e, 32, 0x4000);
    m.put(0x100, e);
    m.put(0x3000, u32s(&[21, 22]));
    m.put(0x4000, [0x5000u64, 0x5100].iter().flat_map(|x| x.to_le_bytes()).collect());
    m.put(0x5000, u32s(&[1, 2]));
    m.put(0x5100, u32s(&[3, 4]));
    let p = run(&ext_args(0, 0x100), &m).unwrap();
    assert_eq!(p.job, CpuJob::ResetPerformanceQuery { syncs: vec![21, 22] });
    assert_eq!(run(&ext_args(1, 0x100), &m), Err(CpuError::Inval), "reset takes no BO");
    // a per-query ids pointer that faults
    m.0.remove(&0x5100);
    assert_eq!(run(&ext_args(0, 0x100), &m), Err(CpuError::Fault));

    // copy
    let mut e = vec![0u8; COPY_PERFORMANCE_QUERY_SIZE];
    hdr(&mut e, 0, EXT_COPY_PERFORMANCE_QUERY);
    e[17] = 1; e[18] = 1;
    put32(&mut e, 20, 8); put32(&mut e, 24, 64); put32(&mut e, 28, 1); put32(&mut e, 32, 3); put32(&mut e, 36, 1);
    put64(&mut e, 40, 0x3000); put64(&mut e, 48, 0x4000);
    m.put(0x100, e);
    m.put(0x4000, 0x5000u64.to_le_bytes().to_vec());
    let p = run(&ext_args(1, 0x100), &m).unwrap();
    assert_eq!(p.job, CpuJob::CopyPerformanceQuery {
        copy: CopyInfo { do_64bit: false, do_partial: true, availability_bit: true, offset: 8, stride: 64 },
        ncounters: 3, syncs: vec![21],
    });
}

#[test]
fn indirect_csd_parse() {
    let mut m = Mem::default();
    let mut e = vec![0u8; INDIRECT_CSD_SIZE];
    hdr(&mut e, 0, EXT_INDIRECT_CSD);
    for i in 0..SUBMIT_CSD_SIZE { e[16 + i] = i as u8; }
    put32(&mut e, 104, 9); put32(&mut e, 108, 0x30); put32(&mut e, 112, 64);
    put32(&mut e, 116, 2); put32(&mut e, 120, 0xffff_ffff); put32(&mut e, 124, 5);
    m.put(0x100, e);
    let p = run(&ext_args(1, 0x100), &m).unwrap();
    match p.job {
        CpuJob::IndirectCsd(i) => {
            assert_eq!(i.indirect, 9);
            assert_eq!((i.offset, i.wg_size), (0x30, 64));
            assert_eq!(i.wg_uniform_offsets, [2, 0xffff_ffff, 5]);
            assert_eq!(i.submit[0], 0);
            assert_eq!(i.submit[87], 87);
        }
        _ => panic!("wrong job"),
    }
}

#[test]
fn multisync_then_cpu_ext_like_mesa() {
    // Mesa: multisync.next -> indirect (set_multisync(.., next=&indirect)); both orders are valid.
    let mut m = Mem::default();
    m.put(0x100, multisync(0x200, 0x2000, 0x3000, 2, 1, QUEUE_CPU));
    m.put(0x2000, sems(&[5, 6]));
    m.put(0x3000, sems(&[7]));
    let mut e = vec![0u8; RESET_TIMESTAMP_QUERY_SIZE];
    hdr(&mut e, 0, EXT_RESET_TIMESTAMP_QUERY);
    put64(&mut e, 16, 0x4000); put32(&mut e, 24, 0); put32(&mut e, 28, 1);
    m.put(0x200, e);
    m.put(0x4000, u32s(&[9]));
    let p = run(&ext_args(1, 0x100), &m).unwrap();
    let ms = p.multisync.unwrap();
    assert_eq!((ms.ptr, ms.ins.clone(), ms.outs.clone(), ms.wait_stage), (0x100, vec![5, 6], vec![7], QUEUE_CPU));
    assert_eq!(ms.gating_ins(), &[5, 6]);
    // other wait stage: the in-syncs do not gate the CPU job
    let mut v = multisync(0x200, 0x2000, 0x3000, 2, 1, 3);
    m.put(0x100, v.clone());
    assert_eq!(run(&ext_args(1, 0x100), &m).unwrap().multisync.unwrap().gating_ins(), &[] as &[u32]);
    // reversed order works too
    v = multisync(0, 0x2000, 0x3000, 2, 1, QUEUE_CPU);
    m.put(0x300, v);
    let mut e = vec![0u8; RESET_TIMESTAMP_QUERY_SIZE];
    hdr(&mut e, 0x300, EXT_RESET_TIMESTAMP_QUERY);
    put64(&mut e, 16, 0x4000); put32(&mut e, 28, 1);
    m.put(0x100, e);
    let p = run(&ext_args(1, 0x100), &m).unwrap();
    assert_eq!(p.multisync.unwrap().outs, vec![7]);
}

#[test]
fn multisync_rules() {
    let mut m = Mem::default();
    // pad must be zero
    let mut v = multisync(0, 0, 0, 0, 0, QUEUE_CPU);
    put32(&mut v, 44, 1);
    m.put(0x100, v);
    assert_eq!(run(&ext_args(1, 0x100), &m), Err(CpuError::Inval));
    // multisync alone is not a CPU job
    m.put(0x100, multisync(0, 0, 0, 0, 0, QUEUE_CPU));
    assert_eq!(run(&ext_args(0, 0x100), &m), Err(CpuError::Inval));
    // two multisyncs with sync entries
    m.put(0x100, multisync(0x200, 0x2000, 0, 1, 0, QUEUE_CPU));
    m.put(0x200, multisync(0, 0x2000, 0, 1, 0, QUEUE_CPU));
    m.put(0x2000, sems(&[1]));
    assert_eq!(run(&ext_args(0, 0x100), &m), Err(CpuError::Inval));
    // unreadable sem arrays
    m.put(0x100, multisync(0, 0x9000, 0, 1, 0, QUEUE_CPU));
    assert_eq!(run(&ext_args(0, 0x100), &m), Err(CpuError::Fault));
    // too many
    m.put(0x100, multisync(0, 0x2000, 0, MAX_SYNCS + 1, 0, QUEUE_CPU));
    assert_eq!(run(&ext_args(0, 0x100), &m), Err(CpuError::Inval));
}

#[test]
fn extension_chain_rules() {
    let mut m = Mem::default();
    // unknown id
    let mut e = vec![0u8; 16];
    hdr(&mut e, 0, 0x42);
    m.put(0x100, e);
    assert_eq!(run(&ext_args(0, 0x100), &m), Err(CpuError::Inval));
    // two CPU job extensions
    let mk = |next: u64| {
        let mut e = vec![0u8; RESET_PERFORMANCE_QUERY_SIZE];
        hdr(&mut e, next, EXT_RESET_PERFORMANCE_QUERY);
        e
    };
    m.put(0x100, mk(0x200));
    m.put(0x200, mk(0));
    assert_eq!(run(&ext_args(0, 0x100), &m), Err(CpuError::Inval));
    // a cycle is bounded
    m.put(0x100, mk(0x100));
    assert!(run(&ext_args(0, 0x100), &m).is_err());
}

#[test]
fn query_count_caps() {
    let mut m = Mem::default();
    let mut e = vec![0u8; RESET_TIMESTAMP_QUERY_SIZE];
    hdr(&mut e, 0, EXT_RESET_TIMESTAMP_QUERY);
    put64(&mut e, 16, 0x3000); put32(&mut e, 28, MAX_QUERIES + 1);
    m.put(0x100, e);
    assert_eq!(run(&ext_args(1, 0x100), &m), Err(CpuError::Inval));
    // an in-range count whose array is unreadable fails on the first chunk, no up-front allocation
    let mut e = vec![0u8; RESET_TIMESTAMP_QUERY_SIZE];
    hdr(&mut e, 0, EXT_RESET_TIMESTAMP_QUERY);
    put64(&mut e, 16, 0x3000); put32(&mut e, 28, MAX_QUERIES);
    m.put(0x100, e);
    assert_eq!(run(&ext_args(1, 0x100), &m), Err(CpuError::Fault));
}

#[test]
fn timestamp_run() {
    let mut bo = vec![0xAAu8; 64];
    let qs = [Query { offset: 8, sync: 1 }, Query { offset: 16, sync: 2 }, Query { offset: 24, sync: 3 }];
    run_timestamp_query(&mut bo, &qs, 0x1122_3344_5566_7788).unwrap();
    assert_eq!(get64(&bo, 8), 0x1122_3344_5566_7788, "query 0 holds the time");
    assert_eq!(get64(&bo, 16), 0);
    assert_eq!(get64(&bo, 24), 0);
    assert_eq!(bo[0], 0xAA);
    assert_eq!(bo[32], 0xAA);
    // out of range: nothing written
    let mut bo = vec![0xAAu8; 16];
    assert_eq!(run_timestamp_query(&mut bo, &[Query { offset: 0, sync: 1 }, Query { offset: 9, sync: 2 }], 5), Err(CpuError::Inval));
    assert!(bo.iter().all(|&b| b == 0xAA));
    assert_eq!(run_timestamp_query(&mut bo, &[Query { offset: u32::MAX, sync: 1 }], 5), Err(CpuError::Inval));
}

#[test]
fn reset_timestamp_run() {
    let mut bo = vec![0xFFu8; 32];
    run_reset_timestamp_queries(&mut bo, &[Query { offset: 8, sync: 1 }, Query { offset: 16, sync: 2 }]).unwrap();
    assert!(bo[8..24].iter().all(|&b| b == 0));
    assert_eq!((bo[7], bo[24]), (0xFF, 0xFF));
    assert_eq!(run_reset_timestamp_queries(&mut bo, &[Query { offset: 25, sync: 1 }]), Err(CpuError::Inval));
}

#[test]
fn copy_timestamp_run_32_and_64() {
    // 64-bit with availability: [value, avail] per query, stride 16 from offset 8
    let copy = CopyInfo { do_64bit: true, do_partial: false, availability_bit: true, offset: 8, stride: 16 };
    let mut dst = vec![0xEEu8; 48];
    run_copy_timestamp(&mut dst, &copy, &[0x1111, 0x2222], &[true, false]).unwrap();
    assert_eq!((get64(&dst, 8), get64(&dst, 16)), (0x1111, 1));
    // unavailable and not partial: the value word is left alone, availability says 0
    assert_eq!(get64(&dst, 24), 0xEEEE_EEEE_EEEE_EEEE);
    assert_eq!(get64(&dst, 32), 0);
    assert_eq!(dst[0], 0xEE);
    assert_eq!(dst[40], 0xEE);

    // 32-bit, partial, no availability bit: value written even when unavailable
    let copy = CopyInfo { do_64bit: false, do_partial: true, availability_bit: false, offset: 0, stride: 4 };
    let mut dst = vec![0xEEu8; 8];
    run_copy_timestamp(&mut dst, &copy, &[0xAABB_CCDD_1234_5678, 7], &[false, false]).unwrap();
    assert_eq!((get32(&dst, 0), get32(&dst, 4)), (0x1234_5678, 7), "truncated to 32 bits");

    // does not fit
    let copy = CopyInfo { do_64bit: true, do_partial: true, availability_bit: true, offset: 0, stride: 16 };
    let mut dst = vec![0u8; 24];
    assert_eq!(run_copy_timestamp(&mut dst, &copy, &[1, 2], &[true, true]), Err(CpuError::Inval));
    assert!(dst.iter().all(|&b| b == 0));
    // zero queries always fit
    run_copy_timestamp(&mut dst, &copy, &[], &[]).unwrap();
}

#[test]
fn copy_performance_run_writes_availability_at_ncounters() {
    let copy = CopyInfo { do_64bit: false, do_partial: false, availability_bit: true, offset: 4, stride: 32 };
    let mut dst = vec![0u8; 80];
    run_copy_performance(&mut dst, &copy, 3, &[true, false]).unwrap();
    assert_eq!(get32(&dst, 4 + 3 * 4), 1);
    assert_eq!(get32(&dst, 4 + 32 + 3 * 4), 0);
    assert_eq!(get32(&dst, 4), 0, "no perfmon: no counter words");
    // no availability bit: nothing at all is written
    let copy = CopyInfo { availability_bit: false, ..copy };
    let mut dst = vec![0x55u8; 8];
    run_copy_performance(&mut dst, &copy, 3, &[true, true]).unwrap();
    assert!(dst.iter().all(|&b| b == 0x55));
    // out of range with availability
    let copy = CopyInfo { availability_bit: true, ..copy };
    assert_eq!(run_copy_performance(&mut dst, &copy, 3, &[true]), Err(CpuError::Inval));
}

#[test]
fn indirect_csd_rewrite() {
    let mut s = [0u8; SUBMIT_CSD_SIZE];
    for i in 0..SUBMIT_CSD_SIZE { s[i] = 0x77; }
    // any zero count: untouched
    let before = s;
    assert!(!rewrite_csd_cfg(&mut s, [4, 0, 2], 64));
    assert_eq!(s, before);
    assert!(rewrite_csd_cfg(&mut s, [4, 3, 2], 64));
    assert_eq!((get32(&s, 0), get32(&s, 4), get32(&s, 8)), (4 << 16, 3 << 16, 2 << 16));
    // DIV_ROUND_UP(64,16) * (4*3*2) - 1
    assert_eq!(get32(&s, 16), 4 * 24 - 1);
    assert_eq!(get32(&s, 12), 0x7777_7777, "cfg[3] untouched");
    assert_eq!(get32(&s, 20), 0x7777_7777, "cfg[5] untouched");
    // wg_size not a multiple of 16 rounds up
    assert!(rewrite_csd_cfg(&mut s, [1, 1, 1], 17));
    assert_eq!(get32(&s, 16), 2 - 1);
    // u32 arithmetic wraps like the C code
    assert!(rewrite_csd_cfg(&mut s, [0x1_0001 >> 1, 1, 1], 16));
    assert_eq!(get32(&s, 0), (0x8000u32) << 16);
}

#[test]
fn indirect_csd_uniform_rewrite() {
    let mut uni = vec![0u8; 32];
    let wg = [10, 20, 30];
    // 0xffffffff skips, indices are u32 slots
    check_uniform_rewrites(&[1, NO_UNIFORM_REWRITE, 7], uni.len()).unwrap();
    apply_uniform_rewrites(&mut uni, &[1, NO_UNIFORM_REWRITE, 7], wg);
    assert_eq!(get32(&uni, 4), 10);
    assert_eq!(get32(&uni, 28), 30);
    assert_eq!(get32(&uni, 8), 0);
    assert_eq!(get32(&uni, 0), 0);
    // slot 8 would be bytes 32..36: outside
    assert_eq!(check_uniform_rewrites(&[8, NO_UNIFORM_REWRITE, NO_UNIFORM_REWRITE], uni.len()), Err(CpuError::Inval));
    assert_eq!(check_uniform_rewrites(&[0x4000_0000, NO_UNIFORM_REWRITE, NO_UNIFORM_REWRITE], uni.len()), Err(CpuError::Inval));
    check_uniform_rewrites(&[NO_UNIFORM_REWRITE; 3], 0).unwrap();
}

#[test]
fn bo_counts_per_job_type() {
    assert_eq!(CpuJob::TimestampQuery(vec![]).bo_count(), 1);
    assert_eq!(CpuJob::ResetTimestampQuery(vec![]).bo_count(), 1);
    assert_eq!(CpuJob::CopyTimestampQuery { copy: CopyInfo::default(), queries: vec![] }.bo_count(), 2);
    assert_eq!(CpuJob::ResetPerformanceQuery { syncs: vec![] }.bo_count(), 0);
    assert_eq!(CpuJob::CopyPerformanceQuery { copy: CopyInfo::default(), ncounters: 0, syncs: vec![] }.bo_count(), 1);
}
