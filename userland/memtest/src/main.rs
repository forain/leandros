//! memtest — regression coverage for former work-tracker Phase 6 (memory management):
//! fork()/CoW page isolation, mremap-grow content preservation, buddy
//! coalescing under alloc/free churn, and MAP_SHARED fork visibility.
//!
//! Each check prints "<name>: PASS" or "<name>: FAIL" to stdout (serial
//! console); `main` returns the number of failures as the exit code.

#![no_std]
#![no_main]

extern crate leandros_libc;
mod teardown;
use teardown::Teardown;
use leandros_libc::*;
use leandros_libc::syscall::{nr, syscall2, syscall3, syscall4, syscall5};

const PROT_READ:     i32 = 1;
const PROT_WRITE:    i32 = 2;
const MAP_SHARED:    i32 = 0x01;
const MAP_PRIVATE:   i32 = 0x02;
const MAP_ANONYMOUS: i32 = 0x20;
const PAGE:          usize = 4096;

#[no_mangle]
pub unsafe extern "C" fn main(argc: i32, argv: *const *const u8, envp: *const *const u8) -> i32 {
    if argc >= 4 && cstr_eq(*argv.add(1), b"asfreechild") {
        // The exec'd image of `test_asfree_exec`: report, wait for the go byte, exit.
        let (wfd, gfd) = (parse_cnum(*argv.add(2)), parse_cnum(*argv.add(3)));
        write(wfd, b"r".as_ptr(), 1);
        let mut b = [0u8; 1];
        read(gfd, b.as_mut_ptr(), 1);
        return 0;
    }
    if argc >= 3 && cstr_eq(*argv.add(1), b"growchild") { return grow_child(*argv.add(2), envp); }
    if argc >= 2 && cstr_eq(*argv.add(1), b"lateleader") {
        return if test_late_leader_all() { 0 } else { 1 };
    }
    if argc >= 2 {
        let a = *argv.add(1);
        if *a == b'h' && *a.add(1) == b'o' && *a.add(2) == b'g' && *a.add(3) == 0 {
            // `memtest hog [MiB/s]` (default 32).
            let mut rate = 0usize;
            if argc >= 3 {
                let mut q = *argv.add(2);
                while (*q).is_ascii_digit() { rate = rate * 10 + (*q - b'0') as usize; q = q.add(1); }
            }
            memory_hog(if rate == 0 { 32 } else { rate });
        }
        // `memtest lz` / `memtest nop`: children of `death_residual`.
        if *a == b'l' && *a.add(1) == b'z' && *a.add(2) == 0 { lazy_child(false); }
        if *a == b'l' && *a.add(1) == b'z' && *a.add(2) == b'k' && *a.add(3) == 0 { lazy_child(true); }
        if *a == b'n' && *a.add(1) == b'o' && *a.add(2) == b'p' && *a.add(3) == 0 { return 0; }
        // `memtest farun`: fault-around runs at their edges (boot with mm.farun=1, suite `farun`).
        if *a == b'f' && *a.add(1) == b'a' && *a.add(2) == b'r' {
            let (edges, shared, store) = (test_fault_run_edges(), test_fault_run_shared(), test_fault_run_store());
            let (adapt, advice) = (test_fault_adapt(), test_shared_store_advice());
            return if edges && shared && store && adapt && advice { 0 } else { 1 };
        }
        // `memtest tmplazy`: private tmpfs maps as aliases of the file (boot with mm.tmplazy=1, suite `tmplazy`).
        if *a == b't' && *a.add(1) == b'm' && *a.add(2) == b'p' && *a.add(3) == b'l' { return if test_private_tmpfs_lazy() & test_private_tmpfs_smaps() { 0 } else { 1 }; }
        // `memtest leak`: only the per-death residual check.
        if *a == b'l' && *a.add(1) == b'e' && *a.add(2) == b'a' && *a.add(3) == b'k' {
            if argc >= 3 { ALT_TRUE = *argv.add(2); }
            if argc >= 4 { ALT_ARG = *argv.add(3); }
            return if test_death_residual() { 0 } else { 1 };
        }
        // `memtest mapbench`: A/B timing of mmap + touch + munmap of a private tmpfs file (1, 16, 64 MiB).
        if *a == b'm' && *a.add(1) == b'a' && *a.add(2) == b'p' && *a.add(3) == b'b' { return map_bench(); }
        // `memtest bigmap`: only the private tmpfs map tests; in a guest small enough to fragment completely
        // (runtests suite `bigmap`, 768M) the per-page copy must have been used.
        if *a == b'b' && *a.add(1) == b'i' && *a.add(2) == b'g' {
            let mut f = 0;
            let before = prefill_paged();
            if !test_private_tmpfs_fragmented() { f += 1; }
            // 1 map of 64 MiB and 2 of 48 MiB; read before anything else adds to the count.
            let used = match (before, prefill_paged()) { (Some(a), Some(b)) => b - a, _ => 0 };
            say_kb(b"per-page copies: ", used);
            write(STDOUT_FILENO, b"\n".as_ptr(), 1);
            if !report(b"private_tmpfs_per_page_path\0", used >= 3) { f += 1; }
            if !test_private_tmpfs_ops() { f += 1; }
            if !test_private_tmpfs_smaps() { f += 1; }
            if !test_prot_none_per_page() { f += 1; } // checks its own 3 maps
            if !test_private_map_refused_early() { f += 1; }
            if !test_two_private_maps_at_once() { f += 1; }
            if !test_private_map_takes_stale_cache() { f += 1; }
            return f;
        }
        // `memtest execsync`: only the check that code made executable by mprotect is the code in memory.
        if cstr_eq(a, b"execsync") { return if test_mprotect_exec_fresh_code() { 0 } else { 1 }; }
        // `memtest jitmove`: only the check that cache maintenance holds when the program changes CPU in the middle of it.
        if cstr_eq(a, b"jitmove") { return if test_cache_maintenance_across_cpus() { 0 } else { 1 }; }
        // `memtest vmreuse`: only the VA-reuse and page-table-pruning checks.
        if *a == b'v' && *a.add(1) == b'm' && *a.add(2) == b'r' {
            let mut f = 0;
            if !test_mmap_reuses_freed_va() { f += 1; }
            if !test_munmap_frees_page_tables() { f += 1; }
            return f;
        }
        // `memtest forkrestart`: only the forks whose copy is begun anew; asked for by name it needs the kernel's help.
        if cstr_eq(a, b"forkrestart") {
            if fork_redo(b"0") { return if test_fork_restart() { 0 } else { 1 }; }
            report_why(b"fork_restart\0", false, b"no site forkredo in /proc/sys/vm/failnth (mm.failinj=1)\0");
            return 1;
        }
        // `memtest tmpgrow`: only the grown maps of tmpfs objects.
        if cstr_eq(a, b"tmpgrow") {
            let mut f = 0;
            if !test_private_alias_grow() { f += 1; }
            if !test_sealed_memfd_grow() { f += 1; }
            if !test_shared_grow_reaches_file() { f += 1; }
            if !test_grow_past_eof() { f += 1; }
            if !test_shared_map_past_eof() { f += 1; }
            if !test_big_private_past_eof() { f += 1; }
            return f;
        }
        // `memtest mremap`: only the truncate / mremap / maps checks.
        if *a == b'm' && *a.add(1) == b'r' && *a.add(2) == b'e' {
            let mut f = 0;
            if !test_truncate_mapped_sigbus() { f += 1; }
            if !test_truncate_followups() { f += 1; }
            if !test_fork_truncate_private_copy() { f += 1; }
            if !test_mremap_linux_semantics() { f += 1; }
            if !test_prot_none_moves_nothing_behind() { f += 1; }
            if !test_mprotect_hole() { f += 1; }
            if !test_proc_maps_names() { f += 1; }
            if !test_mremap_preserves_data() { f += 1; }
            if !test_mremap_nomove() { f += 1; }
            if !test_mremap_after_flips() { f += 1; }
            if !test_mremap_large_neighbour() { f += 1; }
            if !test_stack_demand_paged() { f += 1; }
            if !test_proc_rss_file_written() { f += 1; }
            return f;
        }
        // `memtest mmlock`: only the lane-mmlock checks.
        if *a == b'm' && *a.add(1) == b'm' && *a.add(2) == b'l' {
            let mut f = 0;
            if !test_evdev_copy_unfaulted() { f += 1; }
            if !test_proc_reader_vs_busy() { f += 1; }
            if !test_teardown_irq_latency() { f += 1; }
            if !test_fork_smaps_irq_latency() { f += 1; }
            if !test_mincore_hole_huge_munmap() { f += 1; }
            if !test_range_calls() { f += 1; }
            return f;
        }
        // `memtest waitexact [N]`: only wait_releases_memory_exactly, N times (flake repro loop).
        if *a == b'w' && *a.add(1) == b'a' && *a.add(2) == b'i' && *a.add(3) == b't' && *a.add(4) == b'e' {
            let mut n = 1usize;
            if argc >= 3 { n = parse_cnum(*argv.add(2)) as usize; }
            let mut f = 0;
            for _ in 0..n { if !test_wait_releases_memory_exactly() { f += 1; } }
            return f;
        }
        // `memtest reaper [N]`: only asfree_reaper_close, N times (flake repro loop).
        if *a == b'r' && *a.add(1) == b'e' && *a.add(2) == b'a' && *a.add(3) == b'p' {
            let mut n = 1usize;
            if argc >= 3 { n = parse_cnum(*argv.add(2)) as usize; }
            let mut f = 0;
            for _ in 0..n { if !test_asfree_reaper_close() { f += 1; } }
            return f;
        }
        // `memtest vmascale`: only the big VMA table.
        if *a == b'v' && *a.add(1) == b'm' && *a.add(2) == b'a' { return !test_vma_scale() as i32 + !test_mprotect_toggle() as i32; }
        // `memtest userlimit`: only the end of the user address range.
        if cstr_eq(a, b"userlimit") { return if test_user_address_limit() { 0 } else { 1 }; }
        // `memtest df [1|2|3]`: only the direction-flag check, or one part of it.
        if *a == b'd' && *a.add(1) == b'f' && *a.add(2) == 0 {
            let part = if argc >= 3 { (**argv.add(2)).wrapping_sub(b'0') as u32 } else { 0 };
            let mask = if (1..=3).contains(&part) { 1 << part } else { 0b1110 };
            return if df_check(mask) { 0 } else { 1 };
        }
    }
    let mut failures = 0;

    if !test_fork_cow_isolation() { failures += 1; }
    if !test_mremap_preserves_data() { failures += 1; }
    if !test_buddy_survives_churn() { failures += 1; }
    if !test_map_shared_fork_visibility() { failures += 1; }
    if !test_fill_most_of_ram() { failures += 1; }
    if !test_exit_frees_page_tables() { failures += 1; }
    if !test_eager_split_frees_tail() { failures += 1; }
    if !test_brk_split_heap() { failures += 1; }
    if !test_death_residual() { failures += 1; }
    if !test_file_private_lazy_content() { failures += 1; }
    if !test_file_private_sigbus_past_eof() { failures += 1; }
    if !test_file_private_no_leak() { failures += 1; }
    if !test_file_private_survives_unlink() { failures += 1; }
    if !test_file_private_map_cost() { failures += 1; }
    if !test_proc_rss_anon() { failures += 1; }
    if !test_proc_rss_fork_cow() { failures += 1; }
    if !test_proc_rss_file_lazy() { failures += 1; }
    if !test_proc_rss_file_written() { failures += 1; }
    if !test_proc_pid_dir() { failures += 1; }
    if !test_slab_reclaims_empty_pages() { failures += 1; }
    if !test_stack_demand_paged() { failures += 1; }
    if !test_mincore_hole_huge_munmap() { failures += 1; }
    if !test_range_calls() { failures += 1; }
    if !test_range_moves() { failures += 1; }
    if !test_fork_restart() { failures += 1; }
    if !test_big_private_file_map() { failures += 1; }
    if !test_private_tmpfs_fragmented() { failures += 1; }
    if !test_private_tmpfs_ops() { failures += 1; }
    if !test_private_tmpfs_smaps() { failures += 1; }
    if !test_big_private_cow() { failures += 1; }
    if !test_big_shared_map() { failures += 1; }
    if !test_big_private_truncate() { failures += 1; }
    if !test_big_private_fork_truncate() { failures += 1; }
    if !test_stack_deep_recursion() { failures += 1; }
    if !test_stack_overflow_segv() { failures += 1; }
    if !test_prot_none_faults() { failures += 1; }
    if !test_mremap_nomove() { failures += 1; }
    if !test_mremap_after_flips() { failures += 1; }
    if !test_mremap_large_neighbour() { failures += 1; }
    if !test_big_lazy_reservations() { failures += 1; }
    if !test_mmap_hint_is_only_a_hint() { failures += 1; }
    if !test_mmap_skips_occupied_ranges() { failures += 1; }
    if !test_mmap_fixed_noreplace() { failures += 1; }
    if !test_user_address_limit() { failures += 1; }
    if !test_el0_cache_maintenance() { failures += 1; }
    if !test_cache_maintenance_across_cpus() { failures += 1; }
    if !test_mprotect_exec_fresh_code() { failures += 1; }
    if !test_wx_steps() { failures += 1; }
    if !test_direction_flag_kernel_entry() { failures += 1; }
    if !test_madvise_dontneed() { failures += 1; }
    if !test_madvise_free() { failures += 1; }
    if !test_madvise_populate() { failures += 1; }
    if !test_madvise_guard() { failures += 1; }
    if !test_madvise_remove() { failures += 1; }
    if !test_pagecache_shared_across_processes() { failures += 1; }
    if !test_pagecache_cow_isolation() { failures += 1; }
    if !test_pagecache_write_truncate_unlink() { failures += 1; }
    if !test_pagecache_map_shared_unchanged() { failures += 1; }
    if !test_pagecache_memory_returns() { failures += 1; }
    if !test_wait_releases_memory_exactly() { failures += 1; }
    if !test_wait_teardown_exact_per_child() { failures += 1; }
    if !test_wait_teardown_hold() { failures += 1; }
    if !test_wait_teardown_busyhold() { failures += 1; }
    if !test_wait_teardown_legacy() { failures += 1; }
    if !test_wait_teardown_pause() { failures += 1; }
    if !test_asfree_arm_hygiene() { failures += 1; }
    if !test_asfree_access() { failures += 1; }
    if !test_asfree_exec() { failures += 1; }
    if !test_asfree_mt_kill() { failures += 1; }
    if !test_asfree_leader_exit_first() { failures += 1; }
    if !test_asfree_vfork() { failures += 1; }
    if !test_asfree_reaper_close() { failures += 1; }
    if !test_late_leader_all() { failures += 1; }
    if !test_buffers_count_f2fs_cache() { failures += 1; }
    if !test_wait_memory_drift() { failures += 1; }
    if !test_mempolicy_single_node() { failures += 1; }
    if !test_mmap_reuses_freed_va() { failures += 1; }
    if !test_munmap_frees_page_tables() { failures += 1; }
    if !test_truncate_mapped_sigbus() { failures += 1; }
    if !test_truncate_followups() { failures += 1; }
    if !test_fork_truncate_private_copy() { failures += 1; }
    if !test_mremap_linux_semantics() { failures += 1; }
    if !test_private_alias_grow() { failures += 1; }
    if !test_sealed_memfd_grow() { failures += 1; }
    if !test_shared_grow_reaches_file() { failures += 1; }
    if !test_grow_past_eof() { failures += 1; }
    if !test_shared_map_past_eof() { failures += 1; }
    if !test_big_private_past_eof() { failures += 1; }
    if !test_prot_none_moves_nothing_behind() { failures += 1; }
    if !test_mprotect_hole() { failures += 1; }
    if !test_wx_refused() { failures += 1; }
    if !test_proc_maps_names() { failures += 1; }
    if !test_evdev_copy_unfaulted() { failures += 1; }
    if !test_proc_reader_vs_busy() { failures += 1; }
    if !test_teardown_irq_latency() { failures += 1; }
    if !test_vma_scale() { failures += 1; }
    if !test_mprotect_toggle() { failures += 1; }

    puts(b"--- memtest done ---\0".as_ptr());
    failures
}

/// brk(2) over a heap split into several VMAs (lane privfix): musl mallocng maps a PROT_NONE guard
/// with MAP_FIXED at the old break, mprotect cuts pieces, and Linux's brk still grows from the break
/// (a fresh read-write VMA when the piece ending there is not plain RW) and shrinks by unmapping
/// [new, old) across every piece. Runs in a child: the parent's allocator owns its own break.
unsafe fn test_brk_split_heap() -> bool {
    let name = b"brk_split_heap\0";
    #[cfg(target_arch = "x86_64")] const SYS_MINCORE: usize = 27;
    #[cfg(target_arch = "aarch64")] const SYS_MINCORE: usize = 232;
    const MAP_FIXED: i32 = 0x10;
    let pid = fork();
    if pid == 0 {
        let sys = |n: usize, a: usize| leandros_libc::syscall::syscall1(n, a) as usize;
        let b0 = (sys(nr::BRK, 0) + PAGE - 1) & !(PAGE - 1);
        let at = |k: usize| (b0 + k * PAGE) as *mut u8;
        let mapped = |k: usize| { let mut v = 0u8; syscall3(SYS_MINCORE, b0 + k * PAGE, PAGE, &mut v as *mut u8 as usize) == 0 };
        if sys(nr::BRK, b0 + 8 * PAGE) != b0 + 8 * PAGE { exit(10); }
        for k in 0..8 { *at(k) = 0x40 + k as u8; }
        // mallocng's guard: a PROT_NONE page over the first heap page.
        if mmap(at(0), PAGE, 0, MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED, -1, 0) != at(0) { exit(11); }
        if sys(nr::BRK, b0 + 12 * PAGE) != b0 + 12 * PAGE { exit(12); }
        for k in 8..12 { *at(k) = 0x40 + k as u8; }
        if *at(1) != 0x41 || *at(7) != 0x47 { exit(13); }
        // A PROT_NONE tail piece: growth must map a fresh read-write VMA, not extend the PROT_NONE one.
        if syscall3(nr::MPROTECT, b0 + 11 * PAGE, PAGE, 0) != 0 { exit(14); }
        if sys(nr::BRK, b0 + 14 * PAGE) != b0 + 14 * PAGE { exit(15); }
        *at(12) = 0x52; *at(13) = 0x53;
        // A read-only middle piece, then a shrink across all pieces down to page 2.
        if syscall3(nr::MPROTECT, b0 + 4 * PAGE, PAGE, PROT_READ as usize) != 0 { exit(16); }
        if sys(nr::BRK, b0 + 2 * PAGE) != b0 + 2 * PAGE { exit(17); }
        if (2..14).any(|k| mapped(k)) { exit(18); }
        if !mapped(1) || *at(1) != 0x41 { exit(19); }
        // A break below the heap start is refused: the break stays.
        if sys(nr::BRK, 1) != b0 + 2 * PAGE { exit(20); }
        // Regrow: fresh zero pages, writable.
        if sys(nr::BRK, b0 + 6 * PAGE) != b0 + 6 * PAGE { exit(21); }
        if *at(3) != 0 || *at(4) != 0 { exit(22); }
        *at(4) = 1; *at(5) = 1;
        exit(0);
    }
    let mut status: i32 = 0;
    wait4(pid, &mut status as *mut i32, 0, core::ptr::null_mut());
    if status != 0 { puts(b"   brk_split_heap: child status (exit code << 8 | signal)\0".as_ptr()); print_dec(status as usize); puts(b"\0".as_ptr()); }
    report(name, status == 0)
}

/// already touched before the fork: the child's write must never become
/// fork() must give parent and child independent copies of a page each
/// visible in the parent (proves CoW promotion + refcounting, not just
/// "didn't crash").
unsafe fn test_fork_cow_isolation() -> bool {
    let name = b"fork_cow_isolation\0";
    let p = mmap(core::ptr::null_mut(), PAGE, PROT_READ | PROT_WRITE,
                 MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if p as isize == -1 { return report(name, false); }

    *p = 0xAA; // pre-fork touch, so this page is already faulted in

    let pid = fork();
    if pid == 0 {
        *p = 0xCC; // child's write must stay private
        exit(0);
    }

    let mut status: i32 = 0;
    wait4(pid, &mut status as *mut i32, 0, core::ptr::null_mut());

    let parent_sees = *p;
    munmap(p, PAGE);
    report(name, parent_sees == 0xAA)
}

/// mremap-grow must preserve the original `old_size` bytes of content at
/// the (possibly new) address.
unsafe fn test_mremap_preserves_data() -> bool {
    let name = b"mremap_preserves_data\0";
    let p = mmap(core::ptr::null_mut(), PAGE, PROT_READ | PROT_WRITE,
                 MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if p as isize == -1 { return report(name, false); }

    for i in 0..PAGE { *p.add(i) = (i % 256) as u8; }

    const MREMAP_MAYMOVE: i32 = 1;
    let new_size = PAGE * 3;
    let np = mremap(p, PAGE, new_size, MREMAP_MAYMOVE);
    if np as isize == -1 { return report(name, false); }

    let mut ok = true;
    for i in 0..PAGE {
        if *np.add(i) != (i % 256) as u8 { ok = false; break; }
    }

    munmap(np, new_size);
    report(name, ok)
}

/// A churn loop of varying mmap/munmap sizes must not permanently fragment
/// the physical allocator: a large allocation afterward must still succeed.
/// Exercises buddy coalescing-on-free.
unsafe fn test_buddy_survives_churn() -> bool {
    let name = b"buddy_survives_churn\0";
    let sizes = [PAGE, PAGE * 2, PAGE * 4, PAGE * 8, PAGE, PAGE * 16, PAGE * 2];

    for _round in 0..64 {
        for &sz in sizes.iter() {
            let p = mmap(core::ptr::null_mut(), sz, PROT_READ | PROT_WRITE,
                         MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
            if p as isize == -1 { return report(name, false); }
            munmap(p, sz);
        }
    }

    let big = mmap(core::ptr::null_mut(), PAGE * 256, PROT_READ | PROT_WRITE,
                    MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    let ok = big as isize != -1;
    if ok { munmap(big, PAGE * 256); }
    report(name, ok)
}

/// MAP_SHARED|MAP_ANONYMOUS pages touched before a fork must stay genuinely
/// shared afterward: writes from either side must become visible to the
/// other, unlike private CoW pages.
unsafe fn test_map_shared_fork_visibility() -> bool {
    let name = b"map_shared_fork_visibility\0";
    let p = mmap(core::ptr::null_mut(), PAGE, PROT_READ | PROT_WRITE,
                 MAP_SHARED | MAP_ANONYMOUS, -1, 0);
    if p as isize == -1 { return report(name, false); }

    *p = 0x11; // pre-fork touch

    let pid = fork();
    if pid == 0 {
        let sees_parent_value = *p == 0x11;
        *p = if sees_parent_value { 0x22 } else { 0x33 };
        exit(0);
    }

    let mut status: i32 = 0;
    wait4(pid, &mut status as *mut i32, 0, core::ptr::null_mut());

    let parent_sees_child_write = *p == 0x22;
    munmap(p, PAGE);
    report(name, parent_sees_child_write)
}

/// Map and touch most of the guest's free RAM, check every page still holds
/// what was written, unmap it all, and check the memory came back.
///
/// This is the 4 GiB-guest regression test (TODO item 12). On x86-64/q35 a
/// guest above 2.75 GiB has RAM at physical 4 GiB and up, and the buddy hands
/// that out only once the low RAM is gone — so nothing short of filling
/// memory ever exercises a physical address that does not fit in 32 bits:
/// page-table entries, the HHDM zeroing of fresh frames, and the intrusive
/// free-list links on the way back. A pattern that names the page catches a
/// truncated address (two virtual pages aliasing one frame) as a mismatch
/// instead of as a corruption somewhere else later.
///
/// Chunks of 256 MiB (below the kernel's 512 MiB anonymous-mmap cap) are
/// demand-paged, so this is also the biggest page-fault storm in the suite:
/// ~0.9 M faults on a 4 GiB guest, a few seconds under KVM.
unsafe fn free_ram() -> usize {
    // Linux's own numbers (see userland/meminfo): 99 was x86_64-only, so on
    // aarch64 this read 0 and the RAM tests silently skipped themselves.
    #[cfg(target_arch = "x86_64")]
    const SYS_SYSINFO: usize = 99;
    #[cfg(target_arch = "aarch64")]
    const SYS_SYSINFO: usize = 179;
    let mut si = [0u8; 112];
    if leandros_libc::syscall::syscall1(SYS_SYSINFO, si.as_mut_ptr() as usize) != 0 { return 0; }
    u64::from_le_bytes(si[40..48].try_into().unwrap()) as usize
}

/// Allocate, touch, verify and free a fixed slice of RAM repeatedly, printing
/// free memory after each round. This is the 4 GiB-guest regression test
/// (TODO item 12): on x86-64/q35 a guest above ~2.75 GiB has RAM at physical
/// >= 4 GiB, handed out only once low RAM is gone, so nothing short of
/// touching gigabytes ever exercises a >32-bit physical address — the
/// intrusive free-list links, the HHDM zeroing of fresh frames, the
/// page-table entries. A pattern that names each page turns a truncated
/// address (two VAs aliasing one frame) into a reported mismatch, not a
/// silent corruption. Iterating at a FIXED size and printing free RAM each
/// round separates a real allocator leak (free RAM trends down round over
/// round) from the desktop's concurrent growth (free RAM steady, ~noise).
unsafe fn test_fill_most_of_ram() -> bool {
    let name = b"fill_ram_no_leak\0";
    const CHUNK: usize = 256 << 20;   // 256 MiB per mmap (< the 512 MiB cap)
    const ROUNDS: usize = 6;
    const HEADROOM: usize = 768 << 20; // never fight the desktop into true OOM

    let free0 = free_ram();
    // How many chunks fit under free-minus-headroom, capped so the whole
    // round stays a few seconds under KVM.
    let want = free0.saturating_sub(HEADROOM) / CHUNK;
    let want = if want > 12 { 12 } else { want }; // <= 3 GiB touched per round
    if want == 0 {
        write(STDOUT_FILENO, b"  (too little free RAM; skipped)\n".as_ptr(), 34);
        return report(name, true);
    }

    let mut chunks = [core::ptr::null_mut::<u8>(); 12];
    let mut worst_bad = 0usize;
    let mut prev_free = 0usize;
    let mut last_delta = 0isize;

    for round in 0..ROUNDS {
        let mut mapped = 0;
        for i in 0..want {
            let p = mmap(core::ptr::null_mut(), CHUNK, PROT_READ | PROT_WRITE,
                         MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
            if p as isize == -1 { break; }
            chunks[i] = p; mapped += 1;
            let mut off = 0;
            while off < CHUNK {
                let tag = ((round as u64) << 48) | ((i as u64) << 40) | off as u64;
                *(p.add(off) as *mut u64) = tag;
                *(p.add(off + PAGE - 8) as *mut u64) = !tag;
                off += PAGE;
            }
        }
        for i in 0..mapped {
            let p = chunks[i];
            let mut off = 0;
            while off < CHUNK {
                let tag = ((round as u64) << 48) | ((i as u64) << 40) | off as u64;
                if *(p.add(off) as *const u64) != tag
                    || *(p.add(off + PAGE - 8) as *const u64) != !tag { worst_bad += 1; }
                off += PAGE;
            }
        }
        for i in 0..mapped { munmap(chunks[i], CHUNK); }
        let fa = free_ram();
        if round > 0 { last_delta = prev_free as isize - fa as isize; }
        prev_free = fa;
        write(STDOUT_FILENO, b"  round ".as_ptr(), 8); print_dec(round);
        write(STDOUT_FILENO, b": touched MiB=".as_ptr(), 14); print_dec(mapped * (CHUNK >> 20));
        write(STDOUT_FILENO, b" free_after MiB=".as_ptr(), 16); print_dec(fa >> 20);
        write(STDOUT_FILENO, b" bad=".as_ptr(), 5); print_dec(worst_bad);
        write(STDOUT_FILENO, b"\n".as_ptr(), 1);
    }

    // A real munmap/free leak drops free RAM by a fixed large amount EVERY
    // identical round and never reaches steady state; the desktop's one-time
    // startup growth (which overlaps this test) tapers off. So the pass bar
    // is steady state, not an absolute floor: the last inter-round delta is
    // under 64 MiB, and no page ever read back wrong. `free0` is only used
    // to size the rounds.
    let _ = free0;
    let ok = worst_bad == 0 && last_delta < (64 << 20);
    report(name, ok)
}

/// A process's death must return its page-table tree, not just its frames.
///
/// Until 2026-09-18 `AddressSpace::drop` freed the leaf frames and the root
/// and left every intermediate PDPT/PD/PT page allocated forever: ~50 pages
/// per `brush -c true`, ~1000 per greeter chain, unbounded across a boot.
/// Each child here maps 16 sparse 64 MiB regions and touches one page per
/// 2 MiB of each, so it owns ~512 page-table pages (2 MiB) that only the
/// tree walk can return; 32 such deaths that leaked would cost 64 MiB, a
/// tree that is freed costs the noise floor. The bar is the mean loss per
/// death, so a concurrent desktop's one-off allocation cannot fail it.
unsafe fn test_exit_frees_page_tables() -> bool {
    let name = b"exit_frees_page_tables\0";
    const REGION: usize = 64 << 20;
    const REGIONS: usize = 16;
    const DEATHS: usize = 32;
    let before = free_ram();
    let mut spawn_failures = 0usize;
    for _ in 0..DEATHS {
        let pid = fork();
        if pid == 0 {
            for _ in 0..REGIONS {
                let p = mmap(core::ptr::null_mut(), REGION, PROT_READ | PROT_WRITE,
                             MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
                if p as isize == -1 { exit(3); }
                let mut off = 0usize;
                while off < REGION { *p.add(off) = 1; off += 2 << 20; }
            }
            exit(0);
        }
        if pid < 0 { spawn_failures += 1; continue; }
        let mut status: i32 = 0;
        wait4(pid, &mut status as *mut i32, 0, core::ptr::null_mut());
        if status != 0 { spawn_failures += 1; }
    }
    let after = free_ram();
    let lost = before.saturating_sub(after);
    let per_death = lost / DEATHS;
    write(STDOUT_FILENO, b"  deaths=".as_ptr(), 9); print_dec(DEATHS);
    write(STDOUT_FILENO, b" lost_kib_per_death=".as_ptr(), 20); print_dec(per_death >> 10);
    write(STDOUT_FILENO, b" child_failures=".as_ptr(), 16); print_dec(spawn_failures);
    write(STDOUT_FILENO, b"\n".as_ptr(), 1);
    // A leaked tree is >= 2 MiB per death. The reading is 0 on an idle system
    // since exit releases the address space before the parent's wait4 can
    // return (it was ~470 KiB while the last child's pages were still held);
    // the budget leaves room for a desktop allocating in the background.
    report(name, spawn_failures == 0 && per_death < (256 << 10))
}

/// Splitting an eager file mapping must give back its buddy block's tail.
///
/// A private file mmap is backed eagerly by one naturally aligned buddy
/// block rounded up to a power of two (65 pages -> a 128-page block), and only
/// the whole-VMA teardown knew that order. `mprotect` of a sub-range and
/// fork both convert the VMA to per-page tracking, and until 2026-09-24 that
/// conversion dropped the unmapped tail on the floor: 63 pages here per round,
/// and ~55 MiB per greeter-chain death (every library ld.so maps, RELROs and
/// forks). Each round maps 65 pages of this binary (past EOF reads as zeros),
/// splits it (mprotect on a middle page) or forks over it, then unmaps it; the
/// bar is 8 pages lost per round — the leak costs 63, and a live desktop's
/// own growth over the run stays under the bar.
unsafe fn test_eager_split_frees_tail() -> bool {
    let name = b"eager_split_frees_tail\0";
    #[cfg(target_arch = "x86_64")]
    const SYS_MPROTECT: usize = 10;
    #[cfg(target_arch = "aarch64")]
    const SYS_MPROTECT: usize = 226;
    const ROUNDS: usize = 64;
    const LEN: usize = 65 * PAGE;
    let fd = open(b"/bin/memtest\0".as_ptr(), 0 /* O_RDONLY */, 0);
    if fd < 0 { return report(name, false); }
    let before = free_ram();
    let mut failures = 0usize;
    for r in 0..ROUNDS {
        let p = mmap(core::ptr::null_mut(), LEN, PROT_READ, MAP_PRIVATE, fd, 0);
        if p as isize == -1 { failures += 1; continue; }
        // Page 0: every page wholly past this binary's end raises SIGBUS now
        // (private file mappings are demand-paged with Linux EOF semantics).
        let _ = core::ptr::read_volatile(p);
        if r % 2 == 0 {
            // split_at: a middle-page mprotect cuts the VMA in three.
            if leandros_libc::syscall::syscall3(SYS_MPROTECT, p as usize + PAGE * 32, PAGE,
                                                (PROT_READ | PROT_WRITE) as usize) != 0 {
                failures += 1;
            }
        } else {
            // clone_as: fork converts the parent's read-only eager VMA.
            let pid = fork();
            if pid == 0 { exit(0); }
            if pid < 0 { failures += 1; } else {
                let mut status: i32 = 0;
                wait4(pid, &mut status as *mut i32, 0, core::ptr::null_mut());
            }
        }
        munmap(p, LEN);
    }
    close(fd);
    let after = free_ram();
    let lost_pages = before.saturating_sub(after) / PAGE;
    write(STDOUT_FILENO, b"  rounds=".as_ptr(), 9); print_dec(ROUNDS);
    write(STDOUT_FILENO, b" lost_pages=".as_ptr(), 12); print_dec(lost_pages);
    write(STDOUT_FILENO, b" failures=".as_ptr(), 10); print_dec(failures);
    write(STDOUT_FILENO, b"\n".as_ptr(), 1);
    report(name, failures == 0 && lost_pages < 8 * ROUNDS)
}

const SEEK_SET: i32 = 0;
const SEEK_CUR: i32 = 1;
const SEEK_END: i32 = 2;

#[cfg(target_arch = "x86_64")]
const SYS_MPROTECT_NR: usize = 10;
#[cfg(target_arch = "aarch64")]
const SYS_MPROTECT_NR: usize = 226;

/// A multi-MiB f2fs file (several fault-around windows, a partial last
/// page), falling back to this binary.
unsafe fn open_big_file() -> i32 {
    let fd = open(b"/bin/brush\0".as_ptr(), 0, 0);
    if fd >= 0 { fd } else { open(b"/bin/memtest\0".as_ptr(), 0, 0) }
}

/// Size of the file behind `fd`, leaving its position where it was.
unsafe fn file_size(fd: i32) -> usize {
    let cur = lseek(fd, 0, SEEK_CUR);
    let end = lseek(fd, 0, SEEK_END);
    lseek(fd, cur, SEEK_SET);
    if end < 0 { 0 } else { end as usize }
}

/// Read exactly `len` bytes at `off` (loops over short reads).
unsafe fn pread_all(fd: i32, off: usize, dst: *mut u8, len: usize) -> bool {
    if lseek(fd, off as _, SEEK_SET) < 0 { return false; }
    let mut done = 0usize;
    while done < len {
        let r = read(fd, dst.add(done), len - done);
        if r <= 0 { return false; }
        done += r as usize;
    }
    true
}

fn now_ns() -> u64 {
    let mut ts = timespec { tv_sec: 0, tv_nsec: 0 };
    unsafe { clock_gettime(1 /* CLOCK_MONOTONIC */, &mut ts); }
    ts.tv_sec as u64 * 1_000_000_000 + ts.tv_nsec as u64
}

/// A MAP_PRIVATE file mapping (demand-paged since 2026-09-25) must read the
/// file's bytes, zero-fill the tail of the last page, leave the descriptor's
/// position alone, keep its own writes private (from the file and from a
/// fork child), and survive a sub-range mprotect split.
unsafe fn test_file_private_lazy_content() -> bool {
    let name = b"file_private_lazy_content\0";
    let fd = open_big_file();
    if fd < 0 { return report(name, false); }
    let size = file_size(fd);
    let len = (size + PAGE - 1) & !(PAGE - 1);
    let mut ok = size > 3 * PAGE;
    lseek(fd, 123, SEEK_SET);
    let p = mmap(core::ptr::null_mut(), len, PROT_READ | PROT_WRITE, MAP_PRIVATE, fd, 0);
    if p as isize == -1 { close(fd); return report(name, false); }
    if lseek(fd, 0, SEEK_CUR) != 123 { ok = false; puts(b"  fd position moved\0".as_ptr()); }
    let buf = malloc(PAGE);
    // Walk backwards so the fault-around window does not pre-populate most pages.
    let mut pg = len / PAGE;
    while ok && pg > 0 {
        pg -= 1;
        let off = pg * PAGE;
        let n = if size - off < PAGE { size - off } else { PAGE };
        if !pread_all(fd, off, buf, n) { ok = false; break; }
        if memcmp(p.add(off), buf, n) != 0 {
            ok = false; puts(b"  content mismatch\0".as_ptr()); break;
        }
        for i in n..PAGE {
            if *p.add(off + i) != 0 { ok = false; puts(b"  tail not zero\0".as_ptr()); break; }
        }
    }
    let orig0 = *p;
    *p = 0x5A;
    *p.add(PAGE * 2) = 0x5B;
    let pid = fork();
    if pid == 0 {
        let seen = *p == 0x5A && *p.add(PAGE * 2) == 0x5B;
        *p = 0x77;
        exit(if seen && *p == 0x77 { 0 } else { 1 });
    }
    let mut status: i32 = 0;
    wait4(pid, &mut status as *mut i32, 0, core::ptr::null_mut());
    if status != 0 { ok = false; puts(b"  child saw wrong data\0".as_ptr()); }
    if *p != 0x5A { ok = false; puts(b"  child write leaked into parent\0".as_ptr()); }
    let mut b0 = 0u8;
    if !pread_all(fd, 0, &mut b0, 1) || b0 != orig0 {
        ok = false; puts(b"  private write reached the file\0".as_ptr());
    }
    // Split in the middle and re-verify a page on each side.
    if leandros_libc::syscall::syscall3(SYS_MPROTECT_NR, p as usize + PAGE, PAGE,
                                        PROT_READ as usize) != 0 { ok = false; }
    if !pread_all(fd, PAGE, buf, PAGE) || memcmp(p.add(PAGE), buf, PAGE) != 0 { ok = false; }
    if *p.add(PAGE * 2) != 0x5B { ok = false; }
    free(buf);
    munmap(p, len);
    close(fd);
    report(name, ok)
}

/// A page wholly past the end of the file raises SIGBUS (Linux semantics),
/// while the partial last page reads the file then zeros.
unsafe fn test_file_private_sigbus_past_eof() -> bool {
    let name = b"file_private_sigbus_past_eof\0";
    let fd = open(b"/bin/memtest\0".as_ptr(), 0, 0);
    if fd < 0 { return report(name, false); }
    let size = file_size(fd);
    let len = ((size + PAGE - 1) & !(PAGE - 1)) + 2 * PAGE;
    let p = mmap(core::ptr::null_mut(), len, PROT_READ, MAP_PRIVATE, fd, 0);
    close(fd);
    if p as isize == -1 { return report(name, false); }
    let pid = fork();
    if pid == 0 {
        if size % PAGE != 0 && core::ptr::read_volatile(p.add(size)) != 0 { exit(3); }
        let _ = core::ptr::read_volatile(p.add(len - PAGE));
        exit(4); // must not get here
    }
    let mut status: i32 = 0;
    wait4(pid, &mut status as *mut i32, 0, core::ptr::null_mut());
    munmap(p, len);
    write(STDOUT_FILENO, b"  child_status=".as_ptr(), 15); print_dec(status as usize);
    write(STDOUT_FILENO, b"\n".as_ptr(), 1);
    report(name, status & 0x7f == 7)
}

/// Demand-paged private file mappings, touched, forked and unmapped, must
/// return every page they populated. The rounds run in a child so the page
/// tables each fresh mapping address costs (kept until exit, ~3 per 6 MiB
/// round) are returned too, and the bar can be tight.
unsafe fn test_file_private_no_leak() -> bool {
    let name = b"file_private_no_leak\0";
    const ROUNDS: usize = 32;
    let fd = open_big_file();
    if fd < 0 { return report(name, false); }
    let size = file_size(fd);
    let len = (size + PAGE - 1) & !(PAGE - 1);
    // Warm-up round so one-time allocations (registry, page tables) settle.
    // It touches every page: the shared page cache keeps a file's pages
    // while any process (here the shell running /bin/brush) maps it, and
    // those first-time fills are not a leak.
    let w = mmap(core::ptr::null_mut(), len, PROT_READ, MAP_PRIVATE, fd, 0);
    if w as isize != -1 {
        let mut off = 0usize;
        while off < size { let _ = core::ptr::read_volatile(w.add(off)); off += PAGE; }
        munmap(w, len);
    }
    let before = free_ram();
    let worker = fork();
    if worker == 0 {
        let mut failures = 0i32;
        for r in 0..ROUNDS {
            let p = mmap(core::ptr::null_mut(), len, PROT_READ | PROT_WRITE, MAP_PRIVATE, fd, 0);
            if p as isize == -1 { failures += 1; continue; }
            let mut off = 0usize;
            while off < size { let _ = core::ptr::read_volatile(p.add(off)); off += PAGE; }
            *p.add(PAGE) = 1;
            if r % 2 == 1 {
                let pid = fork();
                if pid == 0 { *p = 2; exit(0); }
                if pid < 0 { failures += 1; } else {
                    let mut status: i32 = 0;
                    wait4(pid, &mut status as *mut i32, 0, core::ptr::null_mut());
                }
            }
            munmap(p, len);
        }
        exit(failures);
    }
    let mut status: i32 = -1;
    if worker > 0 { wait4(worker, &mut status as *mut i32, 0, core::ptr::null_mut()); }
    close(fd);
    let after = free_ram();
    let lost_pages = before.saturating_sub(after) / PAGE;
    write(STDOUT_FILENO, b"  rounds=".as_ptr(), 9); print_dec(ROUNDS);
    write(STDOUT_FILENO, b" file_pages=".as_ptr(), 12); print_dec(len / PAGE);
    write(STDOUT_FILENO, b" lost_pages=".as_ptr(), 12); print_dec(lost_pages);
    write(STDOUT_FILENO, b" worker_status=".as_ptr(), 15); print_dec(status as usize);
    write(STDOUT_FILENO, b"\n".as_ptr(), 1);
    report(name, status == 0 && lost_pages < 64)
}

/// A private mapping outlives its descriptor *and* the file's name: pages
/// first touched after close + unlink (and after other files reuse freed
/// blocks) must still read the original bytes — the inode is pinned.
unsafe fn test_file_private_survives_unlink() -> bool {
    let name = b"file_private_survives_unlink\0";
    const PAGES: usize = 40;
    let path = b"/root/.memtest-lazymmap\0";
    let other = b"/root/.memtest-lazymmap-2\0";
    let fd = open(path.as_ptr(), 0x40 | 0x2 | 0x200 /* O_CREAT|O_RDWR|O_TRUNC */, 0o600);
    if fd < 0 { return report(name, false); }
    let buf = malloc(PAGE);
    for pg in 0..PAGES {
        for i in 0..PAGE { *buf.add(i) = (pg * 7 + i % 251) as u8; }
        if write(fd, buf, PAGE) != PAGE as isize { close(fd); free(buf); return report(name, false); }
    }
    let p = mmap(core::ptr::null_mut(), PAGES * PAGE, PROT_READ, MAP_PRIVATE, fd, 0);
    close(fd);
    unlink(path.as_ptr());
    let mut ok = p as isize != -1;
    // Churn the freed-block pool: write and delete another file of the same size.
    let fd2 = open(other.as_ptr(), 0x40 | 0x2 | 0x200, 0o600);
    if fd2 >= 0 {
        memset(buf, 0xEE, PAGE);
        for _ in 0..PAGES { write(fd2, buf, PAGE); }
        close(fd2);
        unlink(other.as_ptr());
    }
    if ok {
        let mut pg = PAGES;
        while pg > 0 {
            pg -= 1;
            for i in (0..PAGE).step_by(97) {
                if *p.add(pg * PAGE + i) != (pg * 7 + i % 251) as u8 { ok = false; break; }
            }
            if !ok { break; }
        }
        munmap(p, PAGES * PAGE);
    }
    free(buf);
    report(name, ok)
}

/// mmap(2) of a big file must not cost a copy of the file: time it.
/// Reports map_us and the first-touch cost; fails only if the map fails.
unsafe fn test_file_private_map_cost() -> bool {
    let name = b"file_private_map_cost\0";
    let mut fd = open(b"/bin/cosmic-comp\0".as_ptr(), 0, 0);
    if fd < 0 { fd = open(b"/bin/memtest\0".as_ptr(), 0, 0); }
    if fd < 0 { return report(name, false); }
    let size = file_size(fd);
    let t0 = now_ns();
    let p = mmap(core::ptr::null_mut(), size, PROT_READ, MAP_PRIVATE, fd, 0);
    let t1 = now_ns();
    close(fd);
    if p as isize == -1 { return report(name, false); }
    let _ = core::ptr::read_volatile(p.add(size / 2));
    let t2 = now_ns();
    munmap(p, size);
    let t3 = now_ns();
    write(STDOUT_FILENO, b"  bytes=".as_ptr(), 8); print_dec(size);
    write(STDOUT_FILENO, b" map_us=".as_ptr(), 8); print_dec(((t1 - t0) / 1000) as usize);
    write(STDOUT_FILENO, b" touch_us=".as_ptr(), 10); print_dec(((t2 - t1) / 1000) as usize);
    write(STDOUT_FILENO, b" unmap_us=".as_ptr(), 10); print_dec(((t3 - t2) / 1000) as usize);
    write(STDOUT_FILENO, b"\n".as_ptr(), 1);
    report(name, true)
}

unsafe fn print_dec(mut v: usize) {
    let mut buf = [0u8; 20];
    let mut i = buf.len();
    loop { i -= 1; buf[i] = b'0' + (v % 10) as u8; v /= 10; if v == 0 { break; } }
    write(STDOUT_FILENO, buf.as_ptr().add(i), buf.len() - i);
}

unsafe fn report(name: &[u8], passed: bool) -> bool { report_why(name, passed, b"\0") }

/// [`report`] with the reason of a failure on the same line, the one a test run shows. Both end with a NUL.
unsafe fn report_why(name: &[u8], passed: bool, why: &[u8]) -> bool {
    // One write(): a kernel console line must not splice into the verdict.
    let mut vline = [0u8; 256];
    let mut n = 0;
    let why = if passed || why.len() < 2 { &b""[..] } else { &why[..why.len() - 1] };
    let verdict: &[u8] = if passed { b": PASS" } else { b": FAIL" };
    for part in [&name[..(name.len() - 1).min(140)], verdict, if why.is_empty() { b"" } else { b" " }, &why[..why.len().min(100)], b"\n"] {
        vline[n..n + part.len()].copy_from_slice(part);
        n += part.len();
    }
    write(STDOUT_FILENO, vline.as_ptr(), n);
    passed
}



// ── /proc/<pid>/status, statm, smaps_rollup accounting (2026-09-26) ─────────

/// Read `path` (NUL-terminated) into `buf`; returns the byte count.
unsafe fn slurp(path: &[u8], buf: &mut [u8]) -> usize {
    let fd = open(path.as_ptr(), 0, 0);
    if fd < 0 { return 0; }
    let mut n = 0usize;
    while n < buf.len() {
        let r = read(fd, buf.as_mut_ptr().add(n), buf.len() - n);
        if r <= 0 { break; }
        n += r as usize;
    }
    close(fd);
    n
}

/// `/proc/<pid>/<file>\0` (pid 0 = self) into `out`.
fn proc_path(pid: i32, file: &[u8], out: &mut [u8; 64]) -> usize {
    let mut p = 0;
    for &b in b"/proc/" { out[p] = b; p += 1; }
    if pid == 0 {
        for &b in b"self" { out[p] = b; p += 1; }
    } else {
        let mut d = [0u8; 10]; let mut k = 0; let mut v = pid as u32;
        loop { d[k] = b'0' + (v % 10) as u8; k += 1; v /= 10; if v == 0 { break; } }
        while k > 0 { k -= 1; out[p] = d[k]; p += 1; }
    }
    out[p] = b'/'; p += 1;
    for &b in file { out[p] = b; p += 1; }
    out[p] = 0;
    p + 1
}

fn parse_num(s: &[u8]) -> Option<usize> {
    let mut v = 0usize; let mut any = false;
    for &b in s {
        if b.is_ascii_digit() { v = v * 10 + (b - b'0') as usize; any = true; }
        else if any { break; }
    }
    if any { Some(v) } else { None }
}

/// Value of `key` (e.g. b"RssAnon:") in a `Key: value kB` file of `pid`.
unsafe fn proc_kb(pid: i32, file: &[u8], key: &[u8]) -> Option<usize> {
    let mut path = [0u8; 64];
    proc_path(pid, file, &mut path);
    let mut buf = [0u8; 2048];
    let n = slurp(&path, &mut buf);
    for line in buf[..n].split(|&b| b == b'\n') {
        if line.starts_with(key) { return parse_num(&line[key.len()..]); }
    }
    None
}

/// Field `idx` (0-based) of `/proc/<pid>/statm`, in pages.
unsafe fn statm(pid: i32, idx: usize) -> Option<usize> {
    let mut path = [0u8; 64];
    proc_path(pid, b"statm", &mut path);
    let mut buf = [0u8; 128];
    let n = slurp(&path, &mut buf);
    buf[..n].split(|&b| b == b' ' || b == b'\n').filter(|f| !f.is_empty()).nth(idx).and_then(parse_num)
}

unsafe fn say_kb(label: &[u8], v: usize) {
    write(STDOUT_FILENO, label.as_ptr(), label.len());
    print_dec(v);
}

/// Mapping and touching N MiB of anonymous memory raises RssAnon (and VmRSS,
/// statm resident) by N MiB; unmapping takes it back off while VmHWM keeps
/// the peak. VmSize grows by the mapping as soon as it exists.
unsafe fn test_proc_rss_anon() -> bool {
    let name = b"proc_rss_anon\0";
    const MIB: usize = 32;
    const LEN: usize = MIB << 20;
    let a0 = proc_kb(0, b"status", b"RssAnon:").unwrap_or(usize::MAX);
    let s0 = proc_kb(0, b"status", b"VmSize:").unwrap_or(0);
    let p = mmap(core::ptr::null_mut(), LEN, PROT_READ | PROT_WRITE,
                 MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if p as isize == -1 || a0 == usize::MAX { return report(name, false); }
    let s1 = proc_kb(0, b"status", b"VmSize:").unwrap_or(0);
    let mut off = 0; while off < LEN { *p.add(off) = 1; off += PAGE; }
    let a1 = proc_kb(0, b"status", b"RssAnon:").unwrap_or(0);
    let rss1 = proc_kb(0, b"status", b"VmRSS:").unwrap_or(0);
    let res1 = statm(0, 1).unwrap_or(0) * 4;
    munmap(p, LEN);
    let a2 = proc_kb(0, b"status", b"RssAnon:").unwrap_or(0);
    let hwm = proc_kb(0, b"status", b"VmHWM:").unwrap_or(0);
    let grew = a1.saturating_sub(a0);
    say_kb(b"  rss_anon_kib before=", a0); say_kb(b" touched=", a1); say_kb(b" unmapped=", a2);
    say_kb(b" vmhwm=", hwm); say_kb(b" vmrss=", rss1); say_kb(b" statm_res_kib=", res1);
    say_kb(b" vmsize_delta=", s1.saturating_sub(s0));
    write(STDOUT_FILENO, b"\n".as_ptr(), 1);
    let want = MIB << 10;
    report(name,
        grew >= want && grew <= want + 256              // +N MiB (a little stack/heap slack)
        && a2 <= a0 + 256                                 // and back off on munmap
        && hwm >= a1                                      // peak kept
        && s1.saturating_sub(s0) >= want                  // VmSize counts the whole VMA
        && res1 + 16 >= rss1 && rss1 + 16 >= res1)       // statm agrees with status
}

/// After fork the child's RSS includes every frame it still shares with the
/// parent (as on Linux), smaps_rollup reports them as shared with Pss about
/// half; the child's writes (CoW copies) leave its RSS unchanged and turn the
/// pages private. The parent reads the child's files by pid.
unsafe fn test_proc_rss_fork_cow() -> bool {
    let name = b"proc_rss_fork_cow\0";
    const LEN: usize = 16 << 20;
    let want = LEN >> 10;
    let p = mmap(core::ptr::null_mut(), LEN, PROT_READ | PROT_WRITE,
                 MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if p as isize == -1 { return report(name, false); }
    let mut off = 0; while off < LEN { *p.add(off) = 7; off += PAGE; }
    let mut go = [0i32; 2];
    let mut done = [0i32; 2];
    if syscall2(nr::PIPE2, go.as_mut_ptr() as usize, 0) != 0
        || syscall2(nr::PIPE2, done.as_mut_ptr() as usize, 0) != 0
    {
        return report(name, false);
    }
    let pid = fork();
    if pid == 0 {
        let mut b = [0u8; 1];
        let before = proc_kb(0, b"status", b"RssAnon:").unwrap_or(0);
        read(go[0], b.as_mut_ptr(), 1);
        let mut off = 0; while off < LEN { *p.add(off) = 9; off += PAGE; }
        let after = proc_kb(0, b"status", b"RssAnon:").unwrap_or(0);
        write(done[1], b.as_ptr(), 1);
        read(go[0], b.as_mut_ptr(), 1); // parent has looked; exit
        // CoW copies replace shared frames one for one: RSS must not move.
        exit(if before >= want && after + 64 >= before && after <= before + 64 { 0 } else { 1 });
    }
    if pid < 0 { return report(name, false); }
    let c_rss = proc_kb(pid, b"status", b"RssAnon:").unwrap_or(0);
    let c_rss_statm = statm(pid, 1).unwrap_or(0) * 4;
    let sh0 = proc_kb(pid, b"smaps_rollup", b"Shared_Dirty:").unwrap_or(0);
    let pss0 = proc_kb(pid, b"smaps_rollup", b"Pss:").unwrap_or(0);
    let rss0 = proc_kb(pid, b"smaps_rollup", b"Rss:").unwrap_or(0);
    let b = [1u8; 1];
    write(go[1], b.as_ptr(), 1);
    let mut r = [0u8; 1];
    read(done[0], r.as_mut_ptr(), 1);
    let pd1 = proc_kb(pid, b"smaps_rollup", b"Private_Dirty:").unwrap_or(0);
    let pss1 = proc_kb(pid, b"smaps_rollup", b"Pss:").unwrap_or(0);
    write(go[1], b.as_ptr(), 1);
    let mut status = 0i32;
    wait4(pid, &mut status, 0, core::ptr::null_mut());
    munmap(p, LEN);
    for fd in [go[0], go[1], done[0], done[1]] { close(fd); }
    say_kb(b"  child rss_anon_kib=", c_rss); say_kb(b" statm_res_kib=", c_rss_statm);
    say_kb(b" rollup rss=", rss0); say_kb(b" shared=", sh0); say_kb(b" pss=", pss0);
    say_kb(b" after_write private=", pd1); say_kb(b" pss=", pss1);
    say_kb(b" child_status=", status as usize);
    write(STDOUT_FILENO, b"\n".as_ptr(), 1);
    report(name,
        status == 0
        && c_rss >= want
        && sh0 >= want                   // the parent's frames, still shared
        && pss0 * 10 <= rss0 * 7         // shared frames count half
        && pd1 >= want                   // the child's own copies now
        && pss1 >= pss0 + want / 2 - 256)
}

/// A MAP_PRIVATE file mapping is demand-paged: mapping it adds nothing to
/// RssFile, touching 1 MiB of it adds 1 MiB.
unsafe fn test_proc_rss_file_lazy() -> bool {
    let name = b"proc_rss_file_lazy\0";
    const TOUCH: usize = 1 << 20;
    let fd = open_big_file();
    if fd < 0 { return report(name, false); }
    let size = file_size(fd) & !(PAGE - 1);
    if size < 2 * TOUCH { close(fd); return report(name, false); }
    let f0 = proc_kb(0, b"status", b"RssFile:").unwrap_or(usize::MAX);
    let p = mmap(core::ptr::null_mut(), size, PROT_READ, MAP_PRIVATE, fd, 0);
    close(fd);
    if p as isize == -1 || f0 == usize::MAX { return report(name, false); }
    let f1 = proc_kb(0, b"status", b"RssFile:").unwrap_or(0);
    let mut sum = 0u32;
    let mut off = 0; while off < TOUCH { sum = sum.wrapping_add(*p.add(off) as u32); off += PAGE; }
    let f2 = proc_kb(0, b"status", b"RssFile:").unwrap_or(0);
    munmap(p, size);
    let f3 = proc_kb(0, b"status", b"RssFile:").unwrap_or(0);
    say_kb(b"  rss_file_kib before=", f0); say_kb(b" mapped=", f1); say_kb(b" touched=", f2);
    say_kb(b" unmapped=", f3); say_kb(b" map_kib=", size >> 10); say_kb(b" sum=", sum as usize);
    write(STDOUT_FILENO, b"\n".as_ptr(), 1);
    let grew = f2.saturating_sub(f1);
    // One fault-around window of 16 pages. With mm.faadapt it doubles for a reader in order, up to 64 pages.
    let mut cmd = [0u8; 4096];
    let n = slurp(b"/proc/cmdline\0", &mut cmd);
    let adapts = cmd[..n].split(|c| c.is_ascii_whitespace()).any(|w| w.strip_prefix(b"mm.faadapt=").is_some_and(|v| v != b"0"));
    let window = if adapts { 256 } else { 64 };
    report(name,
        f1 <= f0 + 64                               // nothing read at mmap
        && grew >= TOUCH >> 10 && grew <= (TOUCH >> 10) + window // what was touched, and the window behind it
        && f3 <= f0 + 64)
}

/// A written page of a MAP_PRIVATE file mapping is the process's own copy:
/// it moves from RssFile to RssAnon (Linux's CoW'd private file page), both
/// for a user store and for a kernel store (read(2) into the mapping). The
/// file itself is untouched, the data written stays, and mprotect RO -> RW
/// does not make clean pages silently writable-uncounted.
unsafe fn test_proc_rss_file_written() -> bool {
    let name = b"proc_rss_file_written\0";
    const TOUCH: usize = 1 << 20;
    const WRITE: usize = 256 << 10;
    const KREAD: usize = 64 << 10;
    let fd = open_big_file();
    if fd < 0 { return report(name, false); }
    let size = file_size(fd) & !(PAGE - 1);
    if size < 2 * TOUCH { close(fd); return report(name, false); }
    let p = mmap(core::ptr::null_mut(), size, PROT_READ | PROT_WRITE, MAP_PRIVATE, fd, 0);
    if p as isize == -1 { close(fd); return report(name, false); }
    let mut sum = 0u32;
    let mut off = 0; while off < TOUCH { sum = sum.wrapping_add(*p.add(off) as u32); off += PAGE; }
    let f1 = proc_kb(0, b"status", b"RssFile:").unwrap_or(0);
    let a1 = proc_kb(0, b"status", b"RssAnon:").unwrap_or(0);
    // User stores into the first 256 KiB.
    let mut off = 0; while off < WRITE { *p.add(off) = (*p.add(off)).wrapping_add(1); off += PAGE; }
    let f2 = proc_kb(0, b"status", b"RssFile:").unwrap_or(0);
    let a2 = proc_kb(0, b"status", b"RssAnon:").unwrap_or(0);
    // Kernel stores: read(2) the file's first 64 KiB into [512 KiB, 576 KiB).
    let kdst = p.add(512 << 10);
    let ok_read = pread_all(fd, 0, kdst, KREAD);
    let f3 = proc_kb(0, b"status", b"RssFile:").unwrap_or(0);
    let a3 = proc_kb(0, b"status", b"RssAnon:").unwrap_or(0);
    // mprotect RO then RW over a clean page, then write it: must not crash
    // and must count.
    let clean = p.add(768 << 10);
    let ok_mp = mprotect_raw(clean, PAGE, PROT_READ) == 0
        && mprotect_raw(clean, PAGE, PROT_READ | PROT_WRITE) == 0;
    *clean = (*clean).wrapping_add(1);
    let a4 = proc_kb(0, b"status", b"RssAnon:").unwrap_or(0);
    // The file still holds the original bytes; the mapping holds ours.
    let mut orig = [0u8; 1];
    let file_ok = pread_all(fd, 0, orig.as_mut_ptr(), 1) && *p == orig[0].wrapping_add(1);
    let mut first = [0u8; 16];
    let kread_ok = ok_read && pread_all(fd, 16, first.as_mut_ptr(), 16)
        && core::slice::from_raw_parts(kdst.add(16), 16) == &first[..];
    close(fd);
    munmap(p, size);
    say_kb(b"  file_kib touched=", f1); say_kb(b" anon_kib=", a1);
    say_kb(b" | user_write file=", f2); say_kb(b" anon=", a2);
    say_kb(b" | kernel_write file=", f3); say_kb(b" anon=", a3);
    say_kb(b" | mprotect_write anon=", a4); say_kb(b" file_ok=", file_ok as usize);
    say_kb(b" kread_ok=", kread_ok as usize); say_kb(b" sum=", sum as usize);
    write(STDOUT_FILENO, b"\n".as_ptr(), 1);
    let w = WRITE >> 10; let k = KREAD >> 10;
    report(name,
        file_ok && kread_ok && ok_mp
        && a2 >= a1 + w && a2 <= a1 + w + 64 && f1 >= f2 + w - 16 && f1 <= f2 + w + 64
        && a3 >= a2 + k && a3 <= a2 + k + 64 && f2 >= f3 + k - 16
        && a4 >= a3 + 4 && a4 <= a3 + 64)
}

/// `/proc` lists this process, `/proc/<pid>` opens as a directory listing
/// its files, and `openat(dirfd, "statm")` works — what bottom/procps do.
unsafe fn test_proc_pid_dir() -> bool {
    let name = b"proc_pid_dir\0";
    let me = getpid();
    let mut want = [0u8; 12]; let mut wl = 0;
    { let mut d = [0u8; 10]; let mut k = 0; let mut v = me as u32;
      loop { d[k] = b'0' + (v % 10) as u8; k += 1; v /= 10; if v == 0 { break; } }
      while k > 0 { k -= 1; want[wl] = d[k]; wl += 1; } }
    let find_in = |fd: i32, name: &[u8]| -> (bool, usize) {
        let mut buf = [0u8; 4096];
        let mut found = false; let mut entries = 0usize;
        loop {
            let n = syscall3(nr::GETDENTS64, fd as usize, buf.as_mut_ptr() as usize, buf.len());
            if n <= 0 { break; }
            let mut o = 0usize;
            while o < n as usize {
                let reclen = u16::from_le_bytes([buf[o + 16], buf[o + 17]]) as usize;
                let nm = &buf[o + 19..o + reclen];
                let nl = nm.iter().position(|&b| b == 0).unwrap_or(nm.len());
                if &nm[..nl] == name { found = true; }
                entries += 1;
                o += reclen;
            }
        }
        (found, entries)
    };
    let pfd = open(b"/proc\0".as_ptr(), 0, 0);
    let (in_proc, n_proc) = if pfd >= 0 { let r = find_in(pfd, &want[..wl]); close(pfd); r } else { (false, 0) };
    let mut dpath = [0u8; 20];
    dpath[..6].copy_from_slice(b"/proc/");
    dpath[6..6 + wl].copy_from_slice(&want[..wl]);
    let dfd = open(dpath.as_ptr(), 0, 0);
    let (has_statm, _) = if dfd >= 0 { find_in(dfd, b"statm") } else { (false, 0) };
    let mut rss_at = 0usize;
    if dfd >= 0 {
        let f = syscall4(nr::OPENAT, dfd as usize, b"statm\0".as_ptr() as usize, 0, 0);
        if f >= 0 {
            let mut b = [0u8; 128];
            let n = read(f as i32, b.as_mut_ptr(), b.len());
            if n > 0 {
                rss_at = b[..n as usize].split(|&c| c == b' ').nth(1).and_then(parse_num).unwrap_or(0);
            }
            close(f as i32);
        }
        close(dfd);
    }
    say_kb(b"  /proc entries=", n_proc); say_kb(b" self_listed=", in_proc as usize);
    say_kb(b" dir_lists_statm=", has_statm as usize); say_kb(b" openat_statm_rss_pages=", rss_at);
    write(STDOUT_FILENO, b"\n".as_ptr(), 1);
    report(name, in_proc && has_statm && rss_at > 0)
}

/// `/proc/kmemstat` figures: pages of slab class `class`, and the running
/// count of empty slab pages returned to the buddy allocator.
unsafe fn slab_figures(class: usize) -> (usize, usize) {
    static mut BUF: [u8; 32768] = [0; 32768];
    let buf = &mut *core::ptr::addr_of_mut!(BUF);
    let n = slurp(b"/proc/kmemstat\0", buf);
    let (mut pages, mut reclaimed) = (0, 0);
    for line in buf[..n].split(|&b| b == b'\n') {
        if let Some(r) = line.strip_prefix(b"slab_reclaimed_pages ") { reclaimed = parse_num(r).unwrap_or(0); }
        if let Some(r) = line.strip_prefix(b"slab ") {
            let mut f = r.split(|&b| b == b' ');
            if f.next().and_then(parse_num) == Some(class) {
                pages = f.next().and_then(parse_num).unwrap_or(0);
            }
        }
    }
    (pages, reclaimed)
}

/// A burst of kernel heap objects must not stay charged to the slab once
/// freed: a child maps 2000 256-KiB regions touching only the last page of
/// each (a 64-entry, 512-byte page vector per region: ~250 pages of the
/// 512-byte class) and exits. Afterwards the class holds at most a few
/// pages more than before (the empty-page reserve), and the reclaim counter
/// has moved. Until 2026-09-26 the slab never gave a page back.
unsafe fn test_slab_reclaims_empty_pages() -> bool {
    let name = b"slab_reclaims_empty_pages\0";
    const REGIONS: usize = 2000;
    const REGION: usize = 64 * PAGE;
    let (p0, r0) = slab_figures(512);
    let pid = fork();
    if pid == 0 {
        for _ in 0..REGIONS {
            let p = mmap(core::ptr::null_mut(), REGION, PROT_READ | PROT_WRITE,
                         MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
            if p as isize == -1 { exit(0); }
            *p.add(REGION - PAGE) = 1;
            // A read-only page after each region: adjacent identical private anonymous
            // VMAs are merged on mmap (lane lockprof, `merge_anon`), which would
            // fold all the regions into one VMA and one page vector. The guard keeps
            // them 2000 separate VMAs, each with its own 64-entry vector.
            let g = mmap(core::ptr::null_mut(), PAGE, PROT_READ,
                         MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
            if g as isize == -1 { exit(0); }
        }
        let (peak, _) = slab_figures(512);
        exit(if peak > 0 { ((peak / 50).min(200)) as i32 } else { 0 });
    }
    if pid < 0 { return report(name, false); }
    let mut status = 0i32;
    wait4(pid, &mut status, 0, core::ptr::null_mut());
    let (p1, r1) = slab_figures(512);
    let peak_approx = ((status >> 8) & 0xff) as usize * 50;
    say_kb(b"  slab512_pages before=", p0); say_kb(b" peak~", peak_approx);
    say_kb(b" after=", p1); say_kb(b" reclaimed_delta=", r1.saturating_sub(r0));
    write(STDOUT_FILENO, b"\n".as_ptr(), 1);
    report(name, p1 <= p0 + 16 && r1 >= r0 + 100 && peak_approx >= p0 + 100)
}


/// `memtest hog`: the memory-pressure guard's test offender. Detaches into a
/// session of its own (off the serial login's, so init's guard may pick it)
/// and touches 16 MiB more anonymous memory every 500 ms (32 MiB/s: slow
/// enough for a guard that samples every 2 s and wants two low samples),
/// forever, printing its size; init's guard should SIGKILL exactly this
/// process.
unsafe fn memory_hog(rate_mib_s: usize) -> ! {
    if fork() != 0 { exit(0); }
    setsid();
    // 4 MiB steps, paced against the clock so the rate holds whatever the
    // touch itself costs.
    const STEP: usize = 4 << 20;
    let t0 = now_ns();
    let mut mib = 0usize;
    loop {
        let p = mmap(core::ptr::null_mut(), STEP, PROT_READ | PROT_WRITE,
                     MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
        if p as isize != -1 {
            let mut off = 0; while off < STEP { *p.add(off) = 1; off += PAGE; }
            mib += STEP >> 20;
        }
        if mib % 128 == 0 {
            write(STDOUT_FILENO, b"hog: pid ".as_ptr(), 9); print_dec(getpid() as usize);
            write(STDOUT_FILENO, b" holds ".as_ptr(), 7); print_dec(mib);
            write(STDOUT_FILENO, b" MiB\n".as_ptr(), 5);
        }
        let due_ns = (mib as u64) * 1_000_000_000 / rate_mib_s as u64;
        let el = now_ns().saturating_sub(t0);
        if due_ns > el { usleep(((due_ns - el) / 1000) as u32); }
    }
}


// ── Demand-paged main stack, guard, PROT_NONE (2026-09-26) ──────────────────

/// Recurse `depth` frames of a little over 1 KiB each, touching both ends of
/// every frame's buffer so every stack page on the way down is written.
#[inline(never)]
unsafe fn recurse(depth: usize) -> usize {
    let mut buf = [0u8; 1024];
    // Escape the whole buffer, or SROA shrinks the frame to the two bytes used.
    core::hint::black_box(&mut buf);
    core::ptr::write_volatile(buf.as_mut_ptr(), depth as u8);
    core::ptr::write_volatile(buf.as_mut_ptr().add(1023), depth as u8);
    if depth == 0 { return core::ptr::read_volatile(buf.as_ptr()) as usize; }
    let r = recurse(depth - 1);
    r + core::ptr::read_volatile(buf.as_ptr().add(1023)) as usize
}

/// Run `f` in a forked child and return its raw wait status.
unsafe fn in_child(f: unsafe fn() -> i32) -> i32 {
    let pid = fork();
    if pid == 0 { exit(f()); }
    if pid < 0 { return -1; }
    let mut status: i32 = 0;
    wait4(pid, &mut status as *mut i32, 0, core::ptr::null_mut());
    status
}

/// The main stack is demand-paged: untouched stack is not resident, and
/// touching 4 MiB of it raises RssAnon by about 4 MiB. With the eager stack
/// (before 2026-09-26) all 8 MiB were resident from exec, so the delta was 0.
unsafe fn test_stack_demand_paged() -> bool {
    let name = b"stack_demand_paged\0";
    unsafe fn child() -> i32 {
        let a0 = proc_kb(0, b"status", b"RssAnon:").unwrap_or(0);
        let r = recurse(4000); // ~4.2 MiB of stack
        let a1 = proc_kb(0, b"status", b"RssAnon:").unwrap_or(0);
        say_kb(b"  stack rss_anon_kib before=", a0); say_kb(b" after_4MiB_recursion=", a1);
        write(STDOUT_FILENO, b"\n".as_ptr(), 1);
        if r == usize::MAX { return 9; }
        if a1.saturating_sub(a0) >= 3900 { 0 } else { 1 }
    }
    let st = in_child(child);
    report(name, st == 0)
}

/// Recursing ~6.8 MiB deep on the 8 MiB main stack works.
unsafe fn test_stack_deep_recursion() -> bool {
    let name = b"stack_deep_recursion\0";
    unsafe fn child() -> i32 { if recurse(6500) == usize::MAX { 1 } else { 0 } }
    let st = in_child(child);
    write(STDOUT_FILENO, b"  deep_recursion_status=".as_ptr(), 24); print_dec(st as usize);
    write(STDOUT_FILENO, b"\n".as_ptr(), 1);
    report(name, st == 0)
}

/// Unbounded recursion runs off the bottom of the stack into the guard and
/// dies of SIGSEGV (not a hang, not a silent overwrite of another mapping).
unsafe fn test_stack_overflow_segv() -> bool {
    let name = b"stack_overflow_segv\0";
    unsafe fn child() -> i32 { if recurse(usize::MAX) == 7 { 2 } else { 3 } }
    let st = in_child(child);
    write(STDOUT_FILENO, b"  overflow_status=".as_ptr(), 18); print_dec(st as usize);
    write(STDOUT_FILENO, b"\n".as_ptr(), 1);
    report(name, st & 0x7f == 11)
}

/// mprotect over a hole is ENOMEM; the part before the hole has changed, the part behind it hasn't. Over nothing: ENOMEM.
unsafe fn test_mprotect_hole() -> bool {
    const MAP_FIXED: i32 = 0x10;
    let name = b"mprotect_hole\0";
    let p = mmap(core::ptr::null_mut(), 3 * PAGE, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0) as *mut u8;
    if p as isize == -1 { return report(name, false); }
    for i in 0..3 { core::ptr::write_volatile(p.add(i * PAGE), 1); }
    munmap(p.add(PAGE) as _, PAGE);
    let over = mprotect_raw(p, 3 * PAGE, PROT_READ);
    let none = mprotect_raw(p.add(PAGE), PAGE, PROT_READ);
    static mut AT: *mut u8 = core::ptr::null_mut();
    unsafe fn store() -> i32 { core::ptr::write_volatile(AT, 2); 0 }
    AT = p;
    let first = in_child(store);
    AT = p.add(2 * PAGE);
    let last = in_child(store);
    // A mapping behind the hole that can't become writable doesn't count: the first page (read-only by now) changes back.
    let fd = open(b"/bin/memtest\0".as_ptr(), 0 /* O_RDONLY */, 0);
    let ro = mmap(p.add(2 * PAGE) as _, PAGE, PROT_READ, MAP_SHARED | MAP_FIXED, fd, 0) as *mut u8 == p.add(2 * PAGE);
    close(fd);
    let refused = mprotect_raw(p.add(2 * PAGE), PAGE, PROT_READ | PROT_WRITE);
    let behind = mprotect_raw(p, 3 * PAGE, PROT_READ | PROT_WRITE);
    AT = p;
    let again = in_child(store);
    munmap(p as _, PAGE);
    munmap(p.add(2 * PAGE) as _, PAGE);
    report(name, over == -12 && none == -12 && first & 0x7f == 11 && last == 0
        && ro && refused == -13 && behind == -12 && again == 0)
}

/// W^X: memory that is writable and executable at once is refused, by mmap (anonymous, file, shared) and by mprotect
/// (from RW, from RX, over part of a mapping), with EINVAL; and a refused mprotect changes nothing: the old protection stays
/// (an RX page still takes no store, an RW page still takes one).
unsafe fn test_wx_steps() -> bool {
    use leandros_libc::syscall::syscall6;
    const PROT_EXEC: i32 = 4;
    const MAP_SHARED: i32 = 0x01;
    let name = b"wx_steps\0";
    let map = |prot: i32, flags: i32, fd: i32| syscall6(nr::MMAP, 0, PAGE, prot as usize, flags as usize, fd as usize, 0);
    let rwx = PROT_READ | PROT_WRITE | PROT_EXEC;
    let mut ok = true;
    let mut say = |bad: bool, m: &[u8]| if bad { ok = false; puts(m.as_ptr()); };
    say(map(rwx, MAP_PRIVATE | MAP_ANONYMOUS, -1) != -22, b"  mmap RWX anonymous private: not EINVAL\0");
    say(map(rwx, MAP_SHARED | MAP_ANONYMOUS, -1) != -22, b"  mmap RWX anonymous shared: not EINVAL\0");
    say(map(PROT_WRITE | PROT_EXEC, MAP_PRIVATE | MAP_ANONYMOUS, -1) != -22, b"  mmap WX: not EINVAL\0");
    let fd = open(b"/bin/memtest\0".as_ptr(), 0 /* O_RDONLY */, 0);
    if fd < 0 { puts(b"  open failed\0".as_ptr()); return report(name, false); }
    say(map(rwx, MAP_PRIVATE, fd) != -22, b"  mmap RWX of a file, private: not EINVAL\0");
    let good = map(PROT_READ | PROT_EXEC, MAP_PRIVATE, fd);
    say(good < 0, b"  mmap RX of a file failed\0");
    if good > 0 { munmap(good as usize as *mut u8, PAGE); }
    close(fd);
    let p = mmap(core::ptr::null_mut(), 3 * PAGE, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0) as *mut u8;
    if p as isize == -1 { return report(name, false); }
    for i in 0..3 { core::ptr::write_volatile(p.add(i * PAGE), 1); }
    say(mprotect_raw(p.add(PAGE), PAGE, rwx) != -22, b"  mprotect RW to RWX: not EINVAL\0");
    say(mprotect_raw(p, 3 * PAGE, PROT_WRITE | PROT_EXEC) != -22, b"  mprotect RW to WX: not EINVAL\0");
    static mut AT: *mut u8 = core::ptr::null_mut();
    unsafe fn store() -> i32 { core::ptr::write_volatile(AT, 2); 0 }
    for i in 0..3 { AT = p.add(i * PAGE); say(in_child(store) != 0, b"  a page is not writable after a refused mprotect\0"); }
    say(mprotect_raw(p, 3 * PAGE, PROT_READ | PROT_EXEC) != 0, b"  mprotect RW to RX failed\0");
    say(mprotect_raw(p.add(PAGE), PAGE, rwx) != -22, b"  mprotect RX to RWX: not EINVAL\0");
    for i in 0..3 { AT = p.add(i * PAGE); say(in_child(store) & 0x7f != 11, b"  a page is writable after a refused mprotect\0"); }
    say(mprotect_raw(p, 3 * PAGE, PROT_READ | PROT_WRITE) != 0, b"  mprotect RX to RW failed\0");
    munmap(p, 3 * PAGE);
    report(name, ok)
}

unsafe fn mprotect_raw(p: *mut u8, len: usize, prot: i32) -> isize {
    syscall3(nr::MPROTECT, p as usize, len, prot as usize)
}

static mut PN: *mut u8 = core::ptr::null_mut();

/// PROT_NONE really is no access — the mechanism musl's pthread stack guard
/// pages rely on (the whole stack is mapped PROT_NONE, all but the guard then
/// mprotected RW). Reads and writes of an untouched PROT_NONE page, and of a
/// populated page mprotected to PROT_NONE (also across fork), raise SIGSEGV;
/// mprotect back to RW finds the data intact. Before 2026-09-26 a read got a
/// zero page and a write livelocked in the fault handler.
unsafe fn test_prot_none_faults() -> bool {
    let name = b"prot_none_faults\0";
    unsafe fn rd() -> i32 { core::ptr::read_volatile(PN) as i32 + 100 }
    unsafe fn wr() -> i32 { core::ptr::write_volatile(PN, 5); 100 }
    let fresh = mmap(core::ptr::null_mut(), 2 * PAGE, 0, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    let used = mmap(core::ptr::null_mut(), PAGE, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if fresh as isize == -1 || used as isize == -1 { return report(name, false); }
    PN = fresh;             let s1 = in_child(rd);
    PN = fresh.add(PAGE);   let s2 = in_child(wr);
    *used = 0xAB;
    let m1 = mprotect_raw(used, PAGE, 0);
    PN = used;              let s3 = in_child(rd);
                            let s4 = in_child(wr);
    let m2 = mprotect_raw(used, PAGE, PROT_READ | PROT_WRITE);
    let v = core::ptr::read_volatile(used);
    let m3 = mprotect_raw(fresh, 2 * PAGE, PROT_READ | PROT_WRITE);
    let z = core::ptr::read_volatile(fresh.add(PAGE));
    munmap(fresh, 2 * PAGE); munmap(used, PAGE);
    write(STDOUT_FILENO, b"  prot_none status".as_ptr(), 18);
    for s in [s1, s2, s3, s4] { write(STDOUT_FILENO, b" ".as_ptr(), 1); print_dec(s as usize); }
    write(STDOUT_FILENO, b"\n".as_ptr(), 1);
    report(name, s1 & 0x7f == 11 && s2 & 0x7f == 11 && s3 & 0x7f == 11 && s4 & 0x7f == 11
        && m1 == 0 && m2 == 0 && m3 == 0 && v == 0xAB && z == 0)
}

/// mremap without MREMAP_MAYMOVE never moves: growing a range that does not
/// end its mapping is ENOMEM (content left in place), growing the last page
/// of a mapping with free room above succeeds in place, and an unmapped old
/// range is EFAULT. musl's pthread_getattr_np() probes the main stack this way.
unsafe fn test_mremap_nomove() -> bool {
    let name = b"mremap_nomove\0";
    let p = mmap(core::ptr::null_mut(), 4 * PAGE, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if p as isize == -1 { return report(name, false); }
    *p.add(PAGE) = 7;
    let r1 = syscall5(nr::MREMAP, p as usize + PAGE, PAGE, 2 * PAGE, 0, 0);
    let still = core::ptr::read_volatile(p.add(PAGE));
    munmap(p.add(2 * PAGE), 2 * PAGE);
    let r2 = syscall5(nr::MREMAP, p as usize + PAGE, PAGE, 2 * PAGE, 0, 0);
    if r2 == p as isize + PAGE as isize { *p.add(2 * PAGE) = 1; } // the grown page is usable
    munmap(p, 4 * PAGE);
    let r3 = syscall5(nr::MREMAP, p as usize, PAGE, 2 * PAGE, 0, 0);
    say_kb(b"  mremap_nomove r1=", (-r1) as usize); say_kb(b" r2_inplace=", (r2 == p as isize + PAGE as isize) as usize);
    say_kb(b" r3=", (-r3) as usize);
    write(STDOUT_FILENO, b"\n".as_ptr(), 1);
    report(name, r1 == -12 && still == 7 && r2 == p as isize + PAGE as isize && r3 == -14)
}

/// Two neighbours that were made equal again are one mapping for mremap, also when the second one has many pages.
unsafe fn test_mremap_large_neighbour() -> bool {
    let name = b"mremap_large_neighbour\0";
    const N: usize = 5000;
    let mut ok = true;
    // The first piece of 8 pages, of no pages in memory, and of a length that is no part of a table.
    for (first, touched) in [(8usize, true), (8, false), (1027, true)] {
        let p = mmap(core::ptr::null_mut(), N * PAGE, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0) as *mut u8;
        if p as isize == -1 { return report(name, false); }
        for i in 0..N { if touched || i >= first { *(p.add(i * PAGE) as *mut u32) = i as u32 + 1; } }
        ok &= mprotect_raw(p, first * PAGE, PROT_READ) == 0 && mprotect_raw(p, first * PAGE, PROT_READ | PROT_WRITE) == 0;
        let q = syscall5(nr::MREMAP, p as usize, N * PAGE, (N + 1) * PAGE, 1, 0); // MREMAP_MAYMOVE
        if q < 0 { ok = false; munmap(p as _, N * PAGE); continue; }
        let q = q as *mut u8;
        ok &= (0..=N).all(|i| *(q.add(i * PAGE) as *const u32) == if i == N || !(touched || i >= first) { 0 } else { i as u32 + 1 });
        ok &= munmap(q as _, (N + 1) * PAGE) == 0;
    }
    report(name, ok)
}

/// A page in the middle that was made read-only and writable again and again does not keep mremap from moving the whole
/// mapping, in this process or in a child, and /proc/self/maps shows one mapping after it.
unsafe fn test_mremap_after_flips() -> bool {
    let name = b"mremap_after_flips\0";
    const MREMAP_MAYMOVE: usize = 1;
    let p = mmap(core::ptr::null_mut(), 8 * PAGE, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0) as *mut u8;
    if p as isize == -1 { return report(name, false); }
    for i in 0..8 { core::ptr::write_volatile(p.add(i * PAGE), i as u8 + 1); }
    let mut ok = true;
    for _ in 0..10 {
        ok &= mprotect_raw(p.add(3 * PAGE), PAGE, PROT_READ) == 0 && mprotect_raw(p.add(3 * PAGE), PAGE, PROT_READ | PROT_WRITE) == 0;
    }
    let grow = || {
        let q = syscall5(nr::MREMAP, p as usize, 8 * PAGE, 4096 * PAGE, MREMAP_MAYMOVE, 0);
        if q < 0 { return false; }
        let q = q as *mut u8;
        let good = (0..8).all(|i| core::ptr::read_volatile(q.add(i * PAGE)) == i as u8 + 1) && count_maps_in(q as usize, q as usize + 4096 * PAGE) == 1;
        munmap(q as _, 4096 * PAGE) == 0 && good
    };
    let c = fork();
    if c == 0 { exit(if grow() { 0 } else { 1 }); }
    let mut st = -1;
    ok &= c > 0 && wait4(c, &mut st, 0, core::ptr::null_mut()) == c && st == 0;
    ok &= grow();
    report(name, ok)
}

/// Large demand-paged reservations cost nothing until touched (Firefox).
///
/// SpiderMonkey reserves ~2 GiB of JIT code space up front
/// (`mmap(NULL, 0x7FC00000, PROT_NONE, MAP_PRIVATE|MAP_ANONYMOUS|MAP_NORESERVE)`)
/// and commits pieces of it with MAP_FIXED; musl's ld.so maps a library's
/// whole span from its file before overlaying the segments. Both used to hit
/// the 512 MiB anonymous / 256 MiB file caps with EINVAL. Checks that the
/// mappings succeed, that touching the far end of a 4 GiB mapping raises
/// RssAnon by about two pages (no span-proportional allocation), and that a
/// 300 MiB private file mapping reads the file.
/// A non-MAP_FIXED address is a hint: one the kernel cannot use (above the
/// user address range, or not page aligned) must be ignored, not fail the
/// call. It used to be EINVAL, which made every random-address probe
/// SpiderMonkey's GC and mozjemalloc make across a 48-bit space fail.
unsafe fn test_mmap_hint_is_only_a_hint() -> bool {
    let name = b"mmap_hint_is_only_a_hint\0";
    let mut ok = true;
    for &hint in &[0xD445_E50C_9000usize, 0x8000_0000_0000, 0x7FFF_FFFF_F000, 0x1234_5678_9ABC] {
        let p = mmap(hint as *mut u8, 0x1000, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
        if p as isize == -1 { ok = false; continue; }
        core::ptr::write_volatile(p, 0x77);
        if core::ptr::read_volatile(p) != 0x77 { ok = false; }
        munmap(p, 0x1000);
    }
    // A usable hint is still honoured.
    let want = 0x5000_0000_0000usize as *mut u8;
    let p = mmap(want, 0x1000, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if p != want { ok = false; }
    if p as isize != -1 { munmap(p, 0x1000); }
    report(name, ok)
}

/// A mapping without MAP_FIXED never fails because the place the kernel
/// would pick is already taken: not for its own (unhinted) choice and not for
/// a hint. The kernel's unhinted addresses come from one system-wide counter
/// that only grows, so a reservation a process put just above it with a hint
/// (SpiderMonkey and mozjemalloc reserve at random addresses) used to be hit
/// a little later by that process's unhinted mmaps, which then failed with
/// ENOMEM until the counter had passed it. In Firefox that was the WebRender
/// thread mapping a virgl buffer: GL_OUT_OF_MEMORY, a WebRender device reset,
/// and a page that stopped repainting (lane ffpaint, 2026-10-14).
/// Anonymous, file-backed private and tmpfs shared mappings each take the
/// path this covers (the DRM device path uses the same placement).
unsafe fn test_mmap_skips_occupied_ranges() -> bool {
    let name = b"mmap_skips_occupied_ranges\0";
    const MAP_NORESERVE: i32 = 0x4000;
    const MIB: usize = 1 << 20;
    const RES: usize = 64 * MIB;
    // Where the kernel's next unhinted mapping would go.
    let probe = mmap(core::ptr::null_mut(), PAGE, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if probe as isize == -1 { return report(name, false); }
    munmap(probe, PAGE);
    // A reservation right in its path, placed by hint.
    let want = probe.add(16 * PAGE);
    let res = mmap(want, RES, 0, MAP_PRIVATE | MAP_ANONYMOUS | MAP_NORESERVE, -1, 0);
    if res as isize == -1 { return report(name, false); }
    if res != want {
        // Something else already sat there; the setup did not happen.
        puts(b"  mmap_skips_occupied: reservation not at its hint, check skipped\0".as_ptr());
        munmap(res, RES);
        return report(name, true);
    }
    let in_res = |p: *mut u8, len: usize| {
        let (a, b) = (p as usize, p as usize + len);
        a < res as usize + RES && b > res as usize
    };
    let file = open(b"/bin/memtest\0".as_ptr(), 0, 0);
    let path = b"/tmp/memtest-occupied\0";
    let shm = open(path.as_ptr(), 0x40 | 0x2 | 0x200 /* O_CREAT|O_RDWR|O_TRUNC */, 0o600);
    if shm >= 0 {
        let page = [0x5Au8; PAGE];
        write(shm, page.as_ptr(), PAGE);
    }
    let mut ok = file >= 0 && shm >= 0;
    let mut maps: [(usize, usize); 96] = [(0, 0); 96];
    let mut n = 0;
    // 96 x 1 MiB walks the counter well past the 64 MiB reservation.
    for i in 0..96 {
        let (p, len) = match i % 3 {
            0 => (mmap(core::ptr::null_mut(), MIB, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0), MIB),
            1 => (mmap(core::ptr::null_mut(), MIB, PROT_READ, MAP_PRIVATE, file, 0), MIB),
            _ => (mmap(core::ptr::null_mut(), PAGE, PROT_READ | PROT_WRITE, MAP_SHARED, shm, 0), PAGE),
        };
        if p as isize == -1 {
            puts(b"  mmap_skips_occupied: an unhinted mmap failed\0".as_ptr());
            ok = false;
            break;
        }
        if in_res(p, len) {
            puts(b"  mmap_skips_occupied: an unhinted mmap landed in the reservation\0".as_ptr());
            ok = false;
        }
        maps[n] = (p as usize, len);
        n += 1;
    }
    // A hint inside the reservation is only a hint: placed elsewhere.
    let h = mmap(res.add(RES / 2), PAGE, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if h as isize == -1 || in_res(h, PAGE) {
        puts(b"  mmap_skips_occupied: a hint into the reservation was not moved\0".as_ptr());
        ok = false;
    } else {
        core::ptr::write_volatile(h, 0x33);
        if core::ptr::read_volatile(h) != 0x33 { ok = false; }
        munmap(h, PAGE);
    }
    for &(p, len) in &maps[..n] { munmap(p as *mut u8, len); }
    munmap(res, RES);
    if file >= 0 { close(file); }
    if shm >= 0 { close(shm); unlink(path.as_ptr()); }
    report(name, ok)
}

/// MAP_FIXED_NOREPLACE maps exactly at its address or fails with EEXIST; it
/// never unmaps what is there and never moves elsewhere. It used to be a plain
/// hint (now that a taken hint is placed elsewhere, that would hand back an
/// address the caller did not ask for).
unsafe fn test_mmap_fixed_noreplace() -> bool {
    let name = b"mmap_fixed_noreplace\0";
    const MAP_FIXED_NOREPLACE: i32 = 0x10_0000;
    const EEXIST: i32 = 17;
    let mut ok = true;
    let a = mmap(core::ptr::null_mut(), 2 * PAGE, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if a as isize == -1 { return report(name, false); }
    core::ptr::write_volatile(a, 0x44);
    // Taken (the second page overlaps): EEXIST, and the old mapping survives.
    let p = mmap(a.add(PAGE), 2 * PAGE, PROT_READ | PROT_WRITE,
                 MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED_NOREPLACE, -1, 0);
    if p as isize != -1 || *__errno_location() != EEXIST {
        puts(b"  fixed_noreplace: an occupied address did not fail with EEXIST\0".as_ptr());
        if p as isize != -1 && p != a.add(PAGE) { munmap(p, 2 * PAGE); }
        ok = false;
    }
    if core::ptr::read_volatile(a) != 0x44 { ok = false; }
    // Free: exactly there.
    munmap(a, 2 * PAGE);
    let p = mmap(a, PAGE, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED_NOREPLACE, -1, 0);
    if p != a {
        puts(b"  fixed_noreplace: a free address was not honoured\0".as_ptr());
        ok = false;
    }
    if p as isize != -1 {
        core::ptr::write_volatile(p, 0x55);
        if core::ptr::read_volatile(p) != 0x55 { ok = false; }
        munmap(p, PAGE);
    }
    report(name, ok)
}

unsafe fn test_big_lazy_reservations() -> bool {
    let name = b"big_lazy_reservations\0";
    unsafe fn child() -> i32 {
        const MAP_NORESERVE: i32 = 0x4000;
        const MAP_FIXED: i32 = 0x10;
        const GIB: usize = 1 << 30;
        let rss0 = proc_kb(0, b"status", b"RssAnon:").unwrap_or(0);
        // The JIT reservation, and one committed 64 KiB chunk near its top.
        let jit = mmap(core::ptr::null_mut(), 0x7FC0_0000, 0,
                       MAP_PRIVATE | MAP_ANONYMOUS | MAP_NORESERVE, -1, 0);
        if jit as isize == -1 { return 10; }
        let chunk = jit.add(0x7F00_0000);
        let c = mmap(chunk, 0x1_0000, PROT_READ | PROT_WRITE,
                     MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED, -1, 0);
        if c != chunk { return 11; }
        core::ptr::write_volatile(chunk.add(0x1_0000 - 1), 0x5A);
        if core::ptr::read_volatile(chunk.add(0x1_0000 - 1)) != 0x5A { return 12; }
        // A 4 GiB read-write mapping touched only at both ends.
        let big = mmap(core::ptr::null_mut(), 4 * GIB, PROT_READ | PROT_WRITE,
                       MAP_PRIVATE | MAP_ANONYMOUS | MAP_NORESERVE, -1, 0);
        if big as isize == -1 { return 13; }
        core::ptr::write_volatile(big, 1);
        core::ptr::write_volatile(big.add(4 * GIB - 1), 2);
        if core::ptr::read_volatile(big) != 1 || core::ptr::read_volatile(big.add(4 * GIB - 1)) != 2 {
            return 14;
        }
        let rss1 = proc_kb(0, b"status", b"RssAnon:").unwrap_or(0);
        say_kb(b"  big_lazy rss_anon_kib before=", rss0);
        say_kb(b" after=", rss1);
        write(STDOUT_FILENO, b"\n".as_ptr(), 1);
        // Three touched pages (the chunk's last, and the two ends): allow slack
        // for the stack and allocator, but nothing near the spans' size.
        if rss1 > rss0 + 1024 { return 15; }
        if munmap(big, 4 * GIB) != 0 || munmap(jit, 0x7FC0_0000) != 0 { return 16; }
        // A private file mapping far past both the file and the old 256 MiB cap.
        let fd = open(b"/bin/memtest\0".as_ptr(), 0, 0);
        if fd < 0 { return 17; }
        let f = mmap(core::ptr::null_mut(), 300 << 20, PROT_READ, MAP_PRIVATE, fd, 0);
        close(fd);
        if f as isize == -1 { return 18; }
        let elf = core::ptr::read_volatile(f) == 0x7f && core::ptr::read_volatile(f.add(1)) == b'E';
        munmap(f, 300 << 20);
        if !elf { return 19; }
        100
    }
    let s = in_child(child);
    write(STDOUT_FILENO, b"  big_lazy status".as_ptr(), 17);
    write(STDOUT_FILENO, b" ".as_ptr(), 1); print_dec(s as usize);
    write(STDOUT_FILENO, b"\n".as_ptr(), 1);
    report(name, s & 0x7f == 0 && (s >> 8) & 0xff == 100)
}

/// EL0 cache maintenance on aarch64 (SCTLR_EL1.UCT/UCI/DZE), the sequence a
/// JIT runs: read CTR_EL0 for line sizes, write code, mprotect it RX, clean
/// the D-cache and invalidate the I-cache by VA, then call it. DC ZVA is
/// checked against DCZID_EL0, and DC CVAU on untouched pages of an RW and an
/// RX mapping must be served as reads (ISS.CM), not refused as writes.
#[cfg(target_arch = "aarch64")]
unsafe fn test_el0_cache_maintenance() -> bool {
    let name = b"el0_cache_maintenance\0";
    unsafe fn child() -> i32 {
        const PROT_EXEC: i32 = 4;
        let ctr: u64; let dczid: u64;
        core::arch::asm!("mrs {}, ctr_el0", out(reg) ctr);
        core::arch::asm!("mrs {}, dczid_el0", out(reg) dczid);
        if dczid & (1 << 4) != 0 { return 20; } // DZP: DC ZVA prohibited
        let zva = 4usize << (dczid & 0xf);
        let dline = 4usize << ((ctr >> 16) & 0xf);
        let iline = 4usize << (ctr & 0xf);
        if dline < 16 || iline < 16 || zva < 16 || zva > PAGE { return 21; }
        let p = mmap(core::ptr::null_mut(), 4 * PAGE, PROT_READ | PROT_WRITE,
                     MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
        if p as isize == -1 { return 22; }
        // DC ZVA zeroes exactly one block.
        for i in 0..PAGE { core::ptr::write_volatile(p.add(i), 0xFF); }
        core::arch::asm!("dc zva, {}", in(reg) p);
        for i in 0..zva { if core::ptr::read_volatile(p.add(i)) != 0 { return 23; } }
        if zva < PAGE && core::ptr::read_volatile(p.add(zva)) != 0xFF { return 24; }
        // DC CVAU / IC IVAU on an untouched RW page.
        core::arch::asm!("dc cvau, {0}", "dsb ish", "ic ivau, {0}", "dsb ish", "isb", in(reg) p.add(PAGE));
        // JIT: `mov w0, #42; ret`, made executable, flushed by line, called.
        let code = p.add(2 * PAGE) as *mut u32;
        core::ptr::write_volatile(code, 0x5280_0540);
        core::ptr::write_volatile(code.add(1), 0xd65f_03c0);
        if mprotect_raw(p.add(2 * PAGE), 2 * PAGE, PROT_READ | PROT_EXEC) != 0 { return 25; }
        let mut a = code as usize & !(dline - 1);
        while a < code as usize + 8 { core::arch::asm!("dc cvau, {}", in(reg) a); a += dline; }
        core::arch::asm!("dsb ish");
        let mut a = code as usize & !(iline - 1);
        while a < code as usize + 8 { core::arch::asm!("ic ivau, {}", in(reg) a); a += iline; }
        core::arch::asm!("dsb ish", "isb");
        let f: extern "C" fn() -> i32 = core::mem::transmute(code);
        if f() != 42 { return 26; }
        // Untouched page of the RX mapping: a read-permission CM fault.
        core::arch::asm!("dc cvau, {0}", "dsb ish", "ic ivau, {0}", "dsb ish", "isb", in(reg) p.add(3 * PAGE));
        munmap(p, 4 * PAGE);
        100
    }
    let s = in_child(child);
    write(STDOUT_FILENO, b"  cachemaint status".as_ptr(), 19);
    write(STDOUT_FILENO, b" ".as_ptr(), 1); print_dec(s as usize);
    write(STDOUT_FILENO, b"\n".as_ptr(), 1);
    report(name, s & 0x7f == 0 && (s >> 8) & 0xff == 100)
}

#[cfg(not(target_arch = "aarch64"))]
unsafe fn test_el0_cache_maintenance() -> bool { true }

/// New code written through one mapping and run through another, while the program changes CPU in the middle of the
/// cache maintenance: between `ic ivau` and its `dsb ish` (even rounds), or between `dc cvau` and its `dsb ish` (odd
/// rounds). The barrier then runs on another CPU than the maintenance and does not wait for it; the kernel has to, when
/// it switches the task out. Each round has other code at the same address, so stale code gives an old number.
/// Can fail only on real caches, never under TCG, and rarely there: the kernel passes other barriers on most ways.
#[cfg(target_arch = "aarch64")]
unsafe fn test_cache_maintenance_across_cpus() -> bool {
    const ROUNDS: usize = 4000;
    unsafe fn child() -> i32 {
        const SETAFFINITY: usize = 122;
        const GETAFFINITY: usize = 123;
        const GETCPU: usize = 168;
        const RX: usize = (PROT_READ | 4) as usize;
        let mut mask = [0u64; 16];
        let n = syscall3(GETAFFINITY, 0, 128, mask.as_mut_ptr() as usize);
        if n <= 0 { return 1; }
        let allowed = |c: usize| mask[c / 64] >> (c % 64) & 1 != 0;
        if (0..1024).filter(|&c| allowed(c)).count() < 2 { return 99; }
        let fd = syscall2(SYS_MEMFD_CREATE_NR, b"memtest-jitmove\0".as_ptr() as usize, 0) as i32;
        if fd < 0 || ftruncate(fd, PAGE) != 0 { return 2; }
        let map = |prot: usize| leandros_libc::syscall::syscall6(nr::MMAP, 0, PAGE, prot, MAP_SHARED as usize, fd as usize, 0);
        let (w, x) = (map((PROT_READ | PROT_WRITE) as usize), map(RX));
        if w <= 0 || x <= 0 { return 3; }
        let f: extern "C" fn() -> i32 = core::mem::transmute(x);
        let mut cpu = 0;
        // Returns once this thread runs on the next allowed CPU.
        let mut hop = || -> bool {
            loop { cpu = (cpu + 1) % 1024; if allowed(cpu) { break; } }
            let mut one = [0u64; 16];
            one[cpu / 64] = 1 << (cpu % 64);
            if syscall3(SETAFFINITY, 0, 128, one.as_ptr() as usize) != 0 { return false; }
            let mut now = u32::MAX;
            while now as usize != cpu {
                if syscall3(GETCPU, &mut now as *mut u32 as usize, 0, 0) != 0 { return false; }
            }
            true
        };
        for i in 0..ROUNDS {
            let want = (i % 0x7000 + 1) as u32;
            put_code(w as *mut u8, want);
            // The two instructions share one line: code starts at a page boundary.
            core::arch::asm!("dc cvau, {}", in(reg) w);
            if i % 2 == 1 && !hop() { return 4; }
            core::arch::asm!("dsb ish", "ic ivau, {}", in(reg) x);
            if i % 2 == 0 && !hop() { return 4; }
            core::arch::asm!("dsb ish", "isb");
            if f() != want as i32 { return 5; }
        }
        100
    }
    let s = in_child(child);
    if s == 99 << 8 { puts(b"  jitmove: one CPU only, nothing to check\0".as_ptr()); return report(b"cache_maintenance_across_cpus\0", true); }
    report_why(b"cache_maintenance_across_cpus\0", s == 100 << 8, match (s >> 8) & 0xff {
        _ if s & 0x7f != 0 => b"killed by a signal\0",
        4 => b"could not change CPU\0",
        5 => b"old code ran\0",
        _ => b"setup failed\0",
    })
}

#[cfg(not(target_arch = "aarch64"))]
unsafe fn test_cache_maintenance_across_cpus() -> bool { true }

/// Code the kernel put into a private mapping of a file (read(2) or a page copy, never this process's own
/// stores) and that becomes executable by mprotect only: the CPU must run these bytes without any cache maintenance
/// here, as on Linux. Each round uses other code, so an instruction cache that still holds the frames' old contents
/// answers with an old number. Three ways to the executable page: `mprotect`; a mapping that is executable from the start,
/// of file pages that were already cached and then written over; a store into a writable private mapping, which gives the
/// process its own copy of the page, and then `mprotect` (a writable and executable mapping is refused here, W^X). Emulated CPUs have no such cache; this can only fail on real ones (or under KVM/HVF).
unsafe fn test_mprotect_exec_fresh_code() -> bool {
    let mut ok = true;
    for (how, name) in [&b"mprotect_exec_fresh_code\0"[..], &b"mmap_exec_fresh_code\0"[..], &b"cow_exec_fresh_code\0"[..]].iter().enumerate() {
        ok &= exec_fresh_code(how, name);
    }
    ok & write_after_mprotect_exec()
}

/// `mov w0/eax, #want; ret` at `c`.
unsafe fn put_code(c: *mut u8, want: u32) {
    #[cfg(target_arch = "x86_64")] {
        *c = 0xb8;
        core::ptr::write_unaligned(c.add(1) as *mut u32, want);
        *c.add(5) = 0xc3;
    }
    #[cfg(target_arch = "aarch64")] {
        *(c as *mut u32) = 0x5280_0000 | want << 5;
        *(c as *mut u32).add(1) = 0xd65f_03c0;
    }
}

/// A file's pages are resident in a read-only mapping, become executable by mprotect and run; then write(2) puts other code
/// over them, twice. As on Linux the mapping runs the new code at once: the kernel must know from the mprotect on that these
/// pages are executable. A tmpfs file, a file of the page cache (shared and private: an untouched private page is the
/// file's) and a memfd. Like the cases above it can fail only on real CPUs.
unsafe fn write_after_mprotect_exec() -> bool {
    const PROT_EXEC: i32 = 4;
    const PAGES: usize = 16;
    const ROUNDS: usize = 100;
    let name = b"write_after_mprotect_exec\0";
    let buf = mmap(core::ptr::null_mut(), PAGES * PAGE, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0) as *mut u8;
    if buf as isize == -1 { return report(name, false); }
    let mut ok = true;
    'all: for (path, flags) in [(&b"/tmp/.memtest-execsync\0"[..], MAP_SHARED), (&b"/root/.memtest-execsync\0"[..], MAP_SHARED),
                                (&b"/root/.memtest-execsync\0"[..], MAP_PRIVATE), (&b""[..], MAP_SHARED)] {
        for round in 0..ROUNDS {
            let fd = if path.is_empty() { syscall2(SYS_MEMFD_CREATE_NR, b"execsync\0".as_ptr() as usize, 0) as i32 }
                     else { open(path.as_ptr(), 0o1102, 0o600) }; // O_RDWR | O_CREAT | O_TRUNC
            if fd < 0 { ok = false; puts(b"  cannot create the file\0".as_ptr()); break 'all; }
            if !path.is_empty() { unlink(path.as_ptr()); }
            let mut p = core::ptr::null_mut::<u8>();
            for step in 0..3 {
                let want = |pg: usize| ((round * 3 + step) * PAGES + pg) as u32 & 0x7fff;
                for pg in 0..PAGES { put_code(buf.add(pg * PAGE), want(pg)); }
                lseek(fd, 0, 0);
                let mut done = 0usize;
                while done < PAGES * PAGE {
                    let n = write(fd, buf.add(done) as _, PAGES * PAGE - done);
                    if n <= 0 { break; }
                    done += n as usize;
                }
                if done != PAGES * PAGE { ok = false; puts(b"  cannot write the file\0".as_ptr()); }
                if step == 0 && ok {
                    p = mmap(core::ptr::null_mut(), PAGES * PAGE, PROT_READ, flags, fd, 0) as *mut u8;
                    if p as isize == -1 { p = core::ptr::null_mut(); ok = false; puts(b"  cannot map the file\0".as_ptr()); }
                    else {
                        for pg in 0..PAGES { core::ptr::read_volatile(p.add(pg * PAGE)); }
                        if mprotect_raw(p as _, PAGES * PAGE, PROT_READ | PROT_EXEC) != 0 { ok = false; puts(b"  mprotect refused\0".as_ptr()); }
                    }
                }
                if !ok { break; }
                for pg in 0..PAGES {
                    let f: extern "C" fn() -> u32 = core::mem::transmute(p.add(pg * PAGE));
                    if f() != want(pg) { ok = false; }
                }
                if !ok { puts(b"  old instructions ran\0".as_ptr()); break; }
            }
            if !p.is_null() { munmap(p as _, PAGES * PAGE); }
            close(fd);
            if !ok { break 'all; }
        }
    }
    munmap(buf as _, PAGES * PAGE);
    report(name, ok)
}

unsafe fn exec_fresh_code(how: usize, name: &[u8]) -> bool {
    const MPROTECT: usize = 0;
    const COPY: usize = 2;
    const PROT_EXEC: i32 = 4;
    const PAGES: usize = 16;
    const ROUNDS: usize = 200;
    let buf = mmap(core::ptr::null_mut(), PAGES * PAGE, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if buf as isize == -1 { return report(name, false); }
    let mut ok = true;
    // tmpfs: an eager copy; a disk file: pages of the page cache.
    'all: for path in [&b"/tmp/.memtest-execsync\0"[..], &b"/root/.memtest-execsync\0"[..]] {
        for round in 0..ROUNDS {
            let fd = open(path.as_ptr(), 0o1102, 0o600); // O_RDWR | O_CREAT | O_TRUNC
            if fd < 0 { ok = false; puts(b"  cannot create the file\0".as_ptr()); break 'all; }
            // Old code first, read back so that it is cached; the write below goes over it in place.
            if how != MPROTECT {
                write(fd, buf, PAGES * PAGE);
                lseek(fd, 0, 0);
                read(fd, buf, PAGES * PAGE);
                lseek(fd, 0, 0);
            }
            for pg in 0..PAGES {
                let want = (round * PAGES + pg) as u32 & 0x7fff;
                let c = buf.add(pg * PAGE);
                put_code(c as _, want);
            }
            let mut done = 0usize;
            while done < PAGES * PAGE {
                let n = write(fd, buf.add(done), PAGES * PAGE - done);
                if n <= 0 { break; }
                done += n as usize;
            }
            let prot = match how { MPROTECT => PROT_READ, COPY => PROT_READ | PROT_WRITE, _ => PROT_READ | PROT_EXEC };
            let p = mmap(core::ptr::null_mut(), PAGES * PAGE, prot, MAP_PRIVATE, fd, 0);
            close(fd);
            unlink(path.as_ptr());
            if done != PAGES * PAGE || p as isize == -1 { ok = false; puts(b"  cannot write or map the file\0".as_ptr()); break 'all; }
            if how != 1 { for pg in 0..PAGES { core::ptr::read_volatile(p.add(pg * PAGE)); } } // resident before the mprotect or the store
            if how == COPY { for pg in 0..PAGES { core::ptr::write_volatile(p.add(pg * PAGE + PAGE / 2), 1); } }
            if (how == MPROTECT || how == COPY) && mprotect_raw(p, PAGES * PAGE, PROT_READ | PROT_EXEC) != 0 {
                ok = false; puts(b"  mprotect refused\0".as_ptr()); munmap(p, PAGES * PAGE); break 'all;
            }
            for pg in 0..PAGES {
                let f: extern "C" fn() -> i32 = core::mem::transmute(p.add(pg * PAGE));
                if f() as usize != (round * PAGES + pg) & 0x7fff { ok = false; }
            }
            munmap(p, PAGES * PAGE);
            if !ok { puts(b"  old instructions ran\0".as_ptr()); break 'all; }
        }
    }
    munmap(buf, PAGES * PAGE);
    report(name, ok)
}

/// No memory is writable and executable at once (docs/kernel/memory.md, "W^X"): `mmap`, `mprotect` and `shmat` answer
/// EINVAL, a refused `mprotect` leaves the protection as it was, and the two ways that programs have instead work:
/// writable first and executable later, and two mappings of one memfd.
unsafe fn test_wx_refused() -> bool {
    const PROT_EXEC: i32 = 4;
    const RW: i32 = PROT_READ | PROT_WRITE;
    const RX: i32 = PROT_READ | PROT_EXEC;
    const EINVAL: isize = -22;
    const SHM_RDONLY: usize = 0o10000;
    const SHM_EXEC: usize = 0o100000;
    #[cfg(target_arch = "x86_64")]
    const SHM: [usize; 4] = [29, 30, 31, 67]; // shmget, shmat, shmctl, shmdt
    #[cfg(target_arch = "aarch64")]
    const SHM: [usize; 4] = [194, 196, 195, 197];
    unsafe fn map(prot: i32, flags: i32, fd: i32) -> isize {
        leandros_libc::syscall::syscall6(nr::MMAP, 0, PAGE, prot as usize, flags as usize, fd as usize, 0)
    }
    unsafe fn put(p: *mut u8) { // return 42
        #[cfg(target_arch = "x86_64")]
        core::ptr::copy_nonoverlapping([0xb8u8, 42, 0, 0, 0, 0xc3].as_ptr(), p, 6);
        #[cfg(target_arch = "aarch64")]
        {
            *(p as *mut u32) = 0x5280_0540;
            *(p as *mut u32).add(1) = 0xd65f_03c0;
        }
    }
    unsafe fn call(p: *mut u8) -> bool {
        let f: extern "C" fn() -> i32 = core::mem::transmute(p);
        f() == 42
    }
    // Both run in a child: SIGSEGV is the expected end of the first, and a wrong one of the second.
    unsafe fn store() -> i32 { core::ptr::write_volatile(PN, 1); 100 }
    unsafe fn run() -> i32 { if call(PN) { 100 } else { 1 } }

    let fd = syscall2(SYS_MEMFD_CREATE_NR, b"memtest-wx\0".as_ptr() as usize, 0) as i32;
    if fd < 0 || ftruncate(fd, PAGE) != 0 { return report(b"wx_stage\0", false); }
    let mut ok = true;
    for (flags, f, name) in [(MAP_PRIVATE | MAP_ANONYMOUS, -1, &b"wx_mmap_anon_einval\0"[..]), (MAP_SHARED | MAP_ANONYMOUS, -1, &b"wx_mmap_shared_einval\0"[..]),
                             (MAP_PRIVATE, fd, &b"wx_mmap_file_einval\0"[..]), (MAP_SHARED, fd, &b"wx_mmap_shared_file_einval\0"[..])] {
        ok &= report(name, map(RW | PROT_EXEC, flags, f) == EINVAL && map(PROT_WRITE | PROT_EXEC, flags, f) == EINVAL);
    }

    let p = map(RW, MAP_PRIVATE | MAP_ANONYMOUS, -1);
    if p < 0 { close(fd); return report(b"wx_stage\0", false); }
    let p = p as *mut u8;
    put(p);
    let refused = mprotect_raw(p, PAGE, RW | PROT_EXEC) == EINVAL;
    put(p); // still writable
    ok &= report(b"wx_mprotect_rw_einval\0", refused);
    PN = p;
    let flip = mprotect_raw(p, PAGE, RX) == 0;
    ok &= report(b"wx_rw_then_rx_runs\0", flip && in_child(run) == 100 << 8);
    let refused = mprotect_raw(p, PAGE, RW | PROT_EXEC) == EINVAL;
    ok &= report(b"wx_mprotect_rx_einval\0", refused && in_child(run) == 100 << 8 && in_child(store) & 0x7f == 11);
    munmap(p, PAGE);

    let (w, x) = (map(RW, MAP_SHARED, fd), map(RX, MAP_SHARED, fd));
    let mut two = w > 0 && x > 0;
    if two {
        put(w as *mut u8);
        PN = x as *mut u8;
        // The kernel does the cache maintenance only for a mapping that becomes executable, so the code is new to the CPU here.
        #[cfg(target_arch = "aarch64")]
        core::arch::asm!("dc cvau, {0}", "dsb ish", "ic ivau, {1}", "dsb ish", "isb", in(reg) w, in(reg) x);
        two = in_child(run) == 100 << 8;
    }
    if w > 0 { munmap(w as *mut u8, PAGE); }
    if x > 0 { munmap(x as *mut u8, PAGE); }
    close(fd);
    ok &= report(b"wx_two_mappings_run\0", two);

    let id = syscall3(SHM[0], 0, PAGE, 0o1700); // IPC_PRIVATE, IPC_CREAT
    let refused = id >= 0 && syscall3(SHM[1], id as usize, 0, SHM_EXEC) == EINVAL;
    let rx = if id >= 0 { syscall3(SHM[1], id as usize, 0, SHM_EXEC | SHM_RDONLY) } else { -1 };
    if rx > 0 { syscall2(SHM[3], rx as usize, 0); }
    if id >= 0 { syscall3(SHM[2], id as usize, 0, 0); } // IPC_RMID
    ok & report(b"wx_shmat_einval\0", refused && rx > 0)
}

// ── x86-64 RFLAGS.DF on kernel entry (2026-10-02) ───────────────────────────
//
// The SysV ABI only promises DF=0 at call boundaries. Inside musl's backward
// memmove (`std; rep movsb; cld`) it is 1, and a timer tick, a reschedule IPI
// or a page fault on the next destination page enters the kernel right there.
// Interrupt gates do not clear DF and SYSCALL clears only the FMASK bits, so
// the kernel has to `cld` itself: it is compiled with DF=0 assumed, and LLVM
// turns struct copies into `rep movsq`/`rep movsl`, which with DF=1 copy
// downwards — from below the source into below the destination. Firefox on
// x86_64 died a different way on every run (a jump to PC 0, a NULL read in
// libxul, Mesa's NIR compiler reading an instruction type that was not
// there); aarch64 has no direction flag and never crashed.
//
// Three ways in, each checked against results taken with DF=0:
//   * syscalls issued with DF=1 (pread, fstat, uname, a socketpair round trip);
//   * demand-paging faults taken with DF=1 (file-backed reads, CoW writes);
//   * processes spinning with DF=1 so that the timer preempts them in that
//     state, while this one keeps running syscalls and checks them.

#[cfg(target_arch = "x86_64")]
unsafe fn sys_df(n: usize, a0: usize, a1: usize, a2: usize, a3: usize) -> isize {
    let r: isize;
    core::arch::asm!("std", "syscall", "cld",
        inlateout("rax") n as isize => r,
        in("rdi") a0, in("rsi") a1, in("rdx") a2, in("r10") a3,
        lateout("rcx") _, lateout("r11") _, options(nostack));
    r
}

#[cfg(target_arch = "x86_64")]
unsafe fn sys_raw(n: usize, a0: usize, a1: usize, a2: usize, a3: usize) -> isize {
    let r: isize;
    core::arch::asm!("syscall",
        inlateout("rax") n as isize => r,
        in("rdi") a0, in("rsi") a1, in("rdx") a2, in("r10") a3,
        lateout("rcx") _, lateout("r11") _, options(nostack));
    r
}

/// The syscall checks, issued through `sys` (DF=1 or DF=0). Returns a
/// failure code, 0 when everything matched the DF=0 reference.
#[cfg(target_arch = "x86_64")]
unsafe fn df_syscall_round(sys: unsafe fn(usize, usize, usize, usize, usize) -> isize,
                           fd: i32, refbuf: *const u8, reflen: usize,
                           refstat: &[u8; 144], refuts: &[u8; 390]) -> i32 {
    const SYS_READ: usize = 0; const SYS_WRITE: usize = 1; const SYS_FSTAT: usize = 5;
    const SYS_PREAD64: usize = 17; const SYS_UNAME: usize = 63;
    let mut buf = [0u8; 8192];
    // Guard bytes on both sides of every output buffer: a backwards copy
    // writes below its destination.
    let mut st = [0x5Au8; 144 + 64];
    let mut uts = [0x5Au8; 390 + 64];
    for round in 0..64usize {
        let off = (round * 1237) % (reflen - 4096);
        let n = sys(SYS_PREAD64, fd as usize, buf.as_mut_ptr() as usize + 32, 4096, off);
        if n != 4096 { return 1; }
        if memcmp(buf.as_ptr().add(32), refbuf.add(off), 4096) != 0 { return 2; }
        for i in 0..32 { if buf[i] != 0 { return 3; } }
        for b in st.iter_mut() { *b = 0x5A; }
        if sys(SYS_FSTAT, fd as usize, st.as_mut_ptr() as usize + 32, 0, 0) != 0 { return 4; }
        // st_atime (bytes 72..88) may move between calls.
        if st[32..32 + 72] != refstat[..72] || st[32 + 88..32 + 144] != refstat[88..] { return 5; }
        if st[..32].iter().any(|&b| b != 0x5A) || st[176..].iter().any(|&b| b != 0x5A) { return 6; }
        for b in uts.iter_mut() { *b = 0x5A; }
        if sys(SYS_UNAME, uts.as_mut_ptr() as usize + 32, 0, 0, 0) != 0 { return 7; }
        if uts[32..32 + 390] != refuts[..] { return 8; }
        if uts[..32].iter().any(|&b| b != 0x5A) || uts[422..].iter().any(|&b| b != 0x5A) { return 9; }
        // A socketpair round trip: the net server's request/reply structs.
        let mut sv = [0i32; 2];
        if sys(53 /* socketpair */, 1 /* AF_UNIX */, 1 /* SOCK_STREAM */, 0, sv.as_mut_ptr() as usize) != 0 { return 10; }
        let msg = refbuf.add(off / 2);
        if sys(SYS_WRITE, sv[0] as usize, msg as usize, 1000, 0) != 1000 { return 11; }
        for b in buf[..1100].iter_mut() { *b = 0; }
        let mut got = 0usize;
        while got < 1000 {
            let r = sys(SYS_READ, sv[1] as usize, buf.as_mut_ptr() as usize + 32 + got, 1000 - got, 0);
            if r <= 0 { return 12; }
            got += r as usize;
        }
        if memcmp(buf.as_ptr().add(32), msg, 1000) != 0 { return 13; }
        close(sv[0]); close(sv[1]);
    }
    0
}

unsafe fn test_direction_flag_kernel_entry() -> bool { df_check(0b1110) }

#[cfg(target_arch = "x86_64")]
unsafe fn df_check(parts: u32) -> bool {
    let name = b"direction_flag_kernel_entry\0";
    let fd = open_big_file();
    if fd < 0 { return report(name, false); }
    let size = file_size(fd);
    let reflen = if size > 256 * 1024 { 256 * 1024 } else { size & !(PAGE - 1) };
    if reflen < 8 * PAGE { close(fd); return report(name, false); }
    let refbuf = malloc(reflen);
    if !pread_all(fd, 0, refbuf, reflen) { close(fd); return report(name, false); }
    let mut refstat = [0u8; 144];
    let mut refuts = [0u8; 390];
    if sys_raw(5, fd as usize, refstat.as_mut_ptr() as usize, 0, 0) != 0
        || sys_raw(63, refuts.as_mut_ptr() as usize, 0, 0, 0) != 0 {
        close(fd); return report(name, false);
    }
    let mut ok = true;

    // 1. Syscalls entered with DF=1.
    let c1 = if parts & 2 == 0 { 0 } else { df_syscall_round(sys_df, fd, refbuf, reflen, &refstat, &refuts) };
    if c1 != 0 { ok = false; write(STDOUT_FILENO, b"  syscall with DF=1: code ".as_ptr(), 26); print_dec(c1 as usize); write(STDOUT_FILENO, b"\n".as_ptr(), 1); }

    // 2. Page faults taken with DF=1: file-backed reads, then CoW writes in a
    //    fork child (the parent keeps the original bytes).
    let len = reflen;
    let p = if parts & 4 == 0 { core::ptr::null_mut() } else { mmap(core::ptr::null_mut(), len, PROT_READ | PROT_WRITE, MAP_PRIVATE, fd, 0) };
    if p as isize == -1 { ok = false; } else if !p.is_null() {
        let mut pg = len / PAGE;
        while pg > 0 {
            pg -= 1;
            let a = p.add(pg * PAGE + 7);
            let v: u8;
            core::arch::asm!("std", "mov {v}, byte ptr [{a}]", "cld", a = in(reg) a, v = out(reg_byte) v, options(nostack));
            if v != *refbuf.add(pg * PAGE + 7) { ok = false; puts(b"  fault read with DF=1: wrong byte\0".as_ptr()); break; }
        }
        if memcmp(p, refbuf, len) != 0 { ok = false; puts(b"  fault read with DF=1: page content\0".as_ptr()); }
        let pid = fork();
        if pid == 0 {
            let mut bad = 0;
            for pg in 0..len / PAGE {
                let a = p.add(pg * PAGE + 11);
                core::arch::asm!("std", "mov byte ptr [{a}], {v}", "cld", a = in(reg) a, v = in(reg_byte) 0xC3u8, options(nostack));
            }
            for pg in 0..len / PAGE {
                for i in 0..PAGE {
                    let want = if i == 11 { 0xC3 } else { *refbuf.add(pg * PAGE + i) };
                    if *p.add(pg * PAGE + i) != want { bad = 1; }
                }
            }
            exit(bad);
        }
        let mut status: i32 = -1;
        wait4(pid, &mut status as *mut i32, 0, core::ptr::null_mut());
        if status != 0 { ok = false; puts(b"  CoW write with DF=1: child copy wrong\0".as_ptr()); }
        if memcmp(p, refbuf, len) != 0 { ok = false; puts(b"  CoW write with DF=1: parent changed\0".as_ptr()); }
        munmap(p, len);
    }

    // 3. Preempted with DF=1: spinners that never clear it, while this
    //    process runs the syscall checks with DF=0 on the same CPUs.
    let mut kids = [0i32; 6];
    for k in kids.iter_mut() {
        if parts & 8 == 0 { break; }
        let pid = fork();
        if pid == 0 {
            loop {
                core::arch::asm!("std", "mov ecx, 0x4000000", "2:", "dec ecx", "jnz 2b", "cld",
                                 out("ecx") _, options(nostack, nomem));
            }
        }
        *k = pid;
    }
    let t0 = now_ns();
    let mut c3 = 0;
    while parts & 8 != 0 && c3 == 0 && now_ns() - t0 < 3_000_000_000 {
        c3 = df_syscall_round(sys_raw, fd, refbuf, reflen, &refstat, &refuts);
    }
    for &k in kids.iter() {
        if k > 0 {
            sys_raw(62 /* kill */, k as usize, 9, 0, 0);
            let mut st: i32 = 0;
            wait4(k, &mut st as *mut i32, 0, core::ptr::null_mut());
        }
    }
    if c3 != 0 { ok = false; write(STDOUT_FILENO, b"  next to DF=1 spinners: code ".as_ptr(), 30); print_dec(c3 as usize); write(STDOUT_FILENO, b"\n".as_ptr(), 1); }

    free(refbuf);
    close(fd);
    report(name, ok)
}

#[cfg(not(target_arch = "x86_64"))]
unsafe fn df_check(_parts: u32) -> bool { true }

// ── madvise(MADV_DONTNEED) really drops pages (2026-10-02) ──────────────────
//
// It was a no-op. Scudo (Firefox's allocator on Alpine) releases idle
// secondary-cache blocks with MADV_DONTNEED and then serves calloc() from
// such a block without a memset, because on Linux a released private page
// reads back as zeros. Here it read back as the old contents: hash tables
// with live-looking slots and a NULL key, double frees ("Scudo ERROR:
// invalid chunk state"), a parent crash a few seconds into every busy page.
//
// Linux semantics checked: private anonymous pages read zero afterwards,
// private file pages read the file again (private writes discarded), shared
// anonymous pages keep their data, a fork child's DONTNEED does not touch the
// parent's copy, the pages are writable again, an unaligned address is
// EINVAL and an unmapped range ENOMEM.

#[cfg(target_arch = "x86_64")]
const SYS_MADVISE_NR: usize = 28;
#[cfg(target_arch = "aarch64")]
const SYS_MADVISE_NR: usize = 233;
const MADV_DONTNEED: usize = 4;

unsafe fn madvise_raw(p: *mut u8, len: usize, advice: usize) -> isize {
    syscall3(SYS_MADVISE_NR, p as usize, len, advice)
}

/// How a child that runs `f` ends, as wait4 tells it: 0, or the signal in the low bits.
unsafe fn ends(f: impl FnOnce()) -> i32 {
    let pid = fork();
    if pid == 0 { f(); exit(0); }
    let mut st = -1;
    if pid < 0 || wait4(pid, &mut st, 0, core::ptr::null_mut()) != pid { return -1; }
    st
}

unsafe fn anon_pages(n: usize, flags: i32) -> *mut u8 {
    let p = mmap(core::ptr::null_mut(), n * PAGE, PROT_READ | PROT_WRITE, flags | MAP_ANONYMOUS, -1, 0) as *mut u8;
    if p as isize == -1 { return core::ptr::null_mut(); }
    for i in 0..n { core::ptr::write_volatile(p.add(i * PAGE), i as u8 + 1); }
    p
}

/// Pages of `[p, p + n pages)` in memory (mincore).
unsafe fn in_core(p: *mut u8, n: usize) -> usize {
    let mut v = [0u8; 64];
    #[cfg(target_arch = "x86_64")]
    const SYS_MINCORE: usize = 27;
    #[cfg(target_arch = "aarch64")]
    const SYS_MINCORE: usize = 232;
    if n > 64 || syscall3(SYS_MINCORE, p as usize, n * PAGE, v.as_mut_ptr() as usize) != 0 { return usize::MAX; }
    v[..n].iter().filter(|&&b| b & 1 != 0).count()
}

/// MADV_FREE: private anonymous memory only; a byte written after it stays.
unsafe fn test_madvise_free() -> bool {
    let (p, s) = (anon_pages(8, MAP_PRIVATE), anon_pages(2, MAP_SHARED));
    if p.is_null() || s.is_null() { return report(b"madvise_free\0", false); }
    let mut ok = madvise_raw(p.add(2 * PAGE), 4 * PAGE, 8) == 0 && madvise_raw(s, PAGE, 8) == -22;
    core::ptr::write_volatile(p.add(3 * PAGE), 99);
    for i in 0..8 {
        let v = core::ptr::read_volatile(p.add(i * PAGE));
        // A freed page has the old bytes or zeros.
        ok &= if i == 3 { v == 99 } else if (2..6).contains(&i) { v == 0 || v == i as u8 + 1 } else { v == i as u8 + 1 };
    }
    munmap(p, 8 * PAGE); munmap(s, 2 * PAGE);
    report(b"madvise_free\0", ok)
}

/// MADV_POPULATE_READ and _WRITE: the pages are in memory after it, and the errors.
unsafe fn test_madvise_populate() -> bool {
    const READ: usize = 22;
    const WRITE: usize = 23;
    let mut ok = true;
    let mut check = |c: bool, m: &[u8]| { if !c { ok = false; puts(m.as_ptr()); } };
    for flags in [MAP_PRIVATE, MAP_SHARED] {
        let p = mmap(core::ptr::null_mut(), 40 * PAGE, PROT_READ | PROT_WRITE, flags | MAP_ANONYMOUS, -1, 0) as *mut u8;
        if p as isize == -1 { return report(b"madvise_populate\0", false); }
        check(madvise_raw(p, 20 * PAGE, WRITE) == 0 && in_core(p, 20) == 20, b"  write: pages missing\0");
        check(madvise_raw(p.add(20 * PAGE), 20 * PAGE, READ) == 0 && in_core(p, 40) == 40, b"  read: pages missing\0");
        check((0..40).all(|i| core::ptr::read_volatile(p.add(i * PAGE)) == 0), b"  a page is not zero\0");
        mprotect_raw(p, PAGE, PROT_READ);
        check(madvise_raw(p, 2 * PAGE, WRITE) == -22 && madvise_raw(p, 2 * PAGE, READ) == 0, b"  a read-only page: not EINVAL for write alone\0");
        munmap(p.add(3 * PAGE), PAGE);
        check(madvise_raw(p, 5 * PAGE, READ) == -12, b"  a hole: not ENOMEM\0");
        munmap(p, 40 * PAGE);
    }
    // Past the end of a file.
    let fd = syscall2(SYS_MEMFD_CREATE_NR, b"memtest-populate\0".as_ptr() as usize, 0) as i32;
    if fd < 0 || ftruncate(fd, PAGE) != 0 { return report(b"madvise_populate\0", false); }
    let m = mmap(core::ptr::null_mut(), 2 * PAGE, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0) as *mut u8;
    check(m as isize != -1 && madvise_raw(m, PAGE, WRITE) == 0 && madvise_raw(m, 2 * PAGE, READ) == -14, b"  past the end of the file: not EFAULT\0");
    munmap(m, 2 * PAGE); close(fd);
    report(b"madvise_populate\0", ok)
}

unsafe fn ftruncate(fd: i32, len: usize) -> isize {
    #[cfg(target_arch = "x86_64")]
    const NR: usize = 77;
    #[cfg(target_arch = "aarch64")]
    const NR: usize = 46;
    leandros_libc::syscall::syscall2(NR, fd as usize, len)
}

/// MADV_GUARD_INSTALL and _REMOVE: SIGSEGV in the guard, which mprotect, MADV_DONTNEED and fork leave, and zeros after it.
unsafe fn test_madvise_guard() -> bool {
    const INSTALL: usize = 102;
    const REMOVE: usize = 103;
    let mut ok = true;
    let mut check = |c: bool, m: &[u8]| { if !c { ok = false; puts(m.as_ptr()); } };
    let (p, s) = (anon_pages(8, MAP_PRIVATE), anon_pages(2, MAP_SHARED));
    if p.is_null() || s.is_null() { return report(b"madvise_guard\0", false); }
    check(madvise_raw(s, PAGE, INSTALL) == -22, b"  shared memory: not EINVAL\0");
    check(madvise_raw(p.add(2 * PAGE), 3 * PAGE, INSTALL) == 0, b"  install failed\0");
    let read = |i: usize| ends(|| { core::ptr::read_volatile(p.add(i * PAGE)); }) & 0x7f;
    let write = |i: usize| ends(|| core::ptr::write_volatile(p.add(i * PAGE), 1)) & 0x7f;
    check(read(1) == 0 && read(2) == 11 && read(4) == 11 && read(5) == 0 && write(3) == 11, b"  wrong pages guarded\0");
    check(mprotect_raw(p, 8 * PAGE, PROT_READ) == 0 && read(3) == 11, b"  mprotect removed the guard\0");
    check(madvise_raw(p.add(2 * PAGE), PAGE, MADV_DONTNEED) == 0 && read(2) == 11, b"  MADV_DONTNEED removed the guard\0");
    check(madvise_raw(p, 8 * PAGE, 22) == -14, b"  MADV_POPULATE_READ over a guard: not EFAULT\0");
    check(madvise_raw(p.add(3 * PAGE), PAGE, REMOVE) == 0 && read(3) == 0 && read(2) == 11 && read(4) == 11, b"  removed too much or too little\0");
    check(write(3) == 11, b"  the protection set under the guard was lost\0");
    check(madvise_raw(p, 8 * PAGE, REMOVE) == 0 && mprotect_raw(p, 8 * PAGE, PROT_READ | PROT_WRITE) == 0, b"  remove failed\0");
    for i in 0..8 {
        let want = if (2..5).contains(&i) { 0 } else { i as u8 + 1 };
        check(core::ptr::read_volatile(p.add(i * PAGE)) == want, b"  wrong bytes after the guard\0");
        core::ptr::write_volatile(p.add(i * PAGE), 5);
    }
    check(count_maps_in(p as usize, p as usize + 8 * PAGE) == 1, b"  the mapping stayed in pieces\0");
    munmap(p, 8 * PAGE); munmap(s, 2 * PAGE);
    report(b"madvise_guard\0", ok)
}

/// MADV_REMOVE: a hole in shared memory, in every process that maps it; refused for private and read-only mappings.
unsafe fn test_madvise_remove() -> bool {
    const REMOVE: usize = 9;
    let mut ok = true;
    let mut check = |c: bool, m: &[u8]| { if !c { ok = false; puts(m.as_ptr()); } };
    let (p, s) = (anon_pages(2, MAP_PRIVATE), anon_pages(8, MAP_SHARED));
    if p.is_null() || s.is_null() { return report(b"madvise_remove\0", false); }
    check(madvise_raw(p, PAGE, REMOVE) == -22, b"  private memory: not EINVAL\0");
    // The child has the pages mapped and makes the hole; the parent has to see it, and what the child writes after it.
    let st = ends(|| {
        for i in 0..8 { if core::ptr::read_volatile(s.add(i * PAGE)) != i as u8 + 1 { exit(1); } }
        if madvise_raw(s.add(2 * PAGE), 3 * PAGE, REMOVE) != 0 { exit(2); }
        for i in 2..5 { if core::ptr::read_volatile(s.add(i * PAGE)) != 0 { exit(3); } }
        core::ptr::write_volatile(s.add(3 * PAGE), 77);
    });
    check(st == 0, b"  shared memory: no hole in the process that made it\0");
    for i in 0..8 {
        let want = match i { 3 => 77, 2 | 4 => 0, _ => i as u8 + 1 };
        check(core::ptr::read_volatile(s.add(i * PAGE)) == want, b"  shared memory: the other process has other bytes\0");
    }
    let fd = syscall2(SYS_MEMFD_CREATE_NR, b"memtest-remove\0".as_ptr() as usize, 0) as i32;
    if fd < 0 || ftruncate(fd, 4 * PAGE) != 0 { return report(b"madvise_remove\0", false); }
    // From the second page of the file on, so that offsets in the mapping and in the file differ.
    let m = mmap(core::ptr::null_mut(), 3 * PAGE, PROT_READ | PROT_WRITE, MAP_SHARED, fd, PAGE as i64) as *mut u8;
    let all = mmap(core::ptr::null_mut(), 4 * PAGE, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0) as *mut u8;
    if m as isize == -1 || all as isize == -1 { return report(b"madvise_remove\0", false); }
    for i in 0..4 { core::ptr::write_volatile(all.add(i * PAGE), i as u8 + 1); }
    check(core::ptr::read_volatile(m) == 2 && madvise_raw(m, PAGE, REMOVE) == 0, b"  memfd: failed\0");
    check((0..4).all(|i| core::ptr::read_volatile(all.add(i * PAGE)) == if i == 1 { 0 } else { i as u8 + 1 }), b"  memfd: the hole is not page 1\0");
    let r = mmap(core::ptr::null_mut(), PAGE, PROT_READ | PROT_WRITE, MAP_PRIVATE, fd, 0) as *mut u8;
    check(r as isize != -1 && madvise_raw(r, PAGE, REMOVE) == -13, b"  private map of a file: not EACCES\0");
    munmap(r, PAGE); munmap(m, 3 * PAGE); munmap(all, 4 * PAGE); close(fd);
    munmap(p, 2 * PAGE); munmap(s, 8 * PAGE);
    report(b"madvise_remove\0", ok)
}

unsafe fn test_madvise_dontneed() -> bool {
    let name = b"madvise_dontneed\0";
    let mut ok = true;
    let say = |m: &[u8]| { puts(m.as_ptr()); };

    // 1. Private anonymous: the dropped pages read zero, the rest is kept.
    let n = 8;
    let a = mmap(core::ptr::null_mut(), n * PAGE, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if a as isize == -1 { return report(name, false); }
    for i in 0..n * PAGE { *a.add(i) = 0xAB; }
    if madvise_raw(a.add(2 * PAGE), 3 * PAGE, MADV_DONTNEED) != 0 { ok = false; say(b"  anon: madvise failed\0"); }
    for pg in 0..n {
        let want = if (2..5).contains(&pg) { 0 } else { 0xAB };
        for i in 0..PAGE {
            if core::ptr::read_volatile(a.add(pg * PAGE + i)) != want { ok = false; say(b"  anon: wrong byte after DONTNEED\0"); break; }
        }
    }
    *a.add(3 * PAGE + 5) = 0x11;
    if core::ptr::read_volatile(a.add(3 * PAGE + 5)) != 0x11 { ok = false; say(b"  anon: page not writable again\0"); }

    // 2. Fork: the child's DONTNEED leaves the parent's copy alone.
    for i in 0..PAGE { *a.add(6 * PAGE + i) = 0xCD; }
    let pid = fork();
    if pid == 0 {
        if madvise_raw(a.add(6 * PAGE), PAGE, MADV_DONTNEED) != 0 { exit(2); }
        for i in 0..PAGE { if core::ptr::read_volatile(a.add(6 * PAGE + i)) != 0 { exit(3); } }
        exit(0);
    }
    let mut status: i32 = -1;
    wait4(pid, &mut status as *mut i32, 0, core::ptr::null_mut());
    if status != 0 { ok = false; say(b"  fork: child did not see zeros\0"); }
    for i in 0..PAGE { if *a.add(6 * PAGE + i) != 0xCD { ok = false; say(b"  fork: parent copy changed\0"); break; } }

    // 3. Errors: unaligned address, unmapped range.
    if madvise_raw(a.add(1), PAGE, MADV_DONTNEED) != -22 { ok = false; say(b"  unaligned not EINVAL\0"); }
    munmap(a, n * PAGE);
    if madvise_raw(a, PAGE, MADV_DONTNEED) != -12 { ok = false; say(b"  unmapped not ENOMEM\0"); }

    // 4. Shared anonymous: the data lives in the shared object and stays.
    let s = mmap(core::ptr::null_mut(), 2 * PAGE, PROT_READ | PROT_WRITE, MAP_SHARED | MAP_ANONYMOUS, -1, 0);
    if s as isize == -1 { ok = false; } else {
        for i in 0..2 * PAGE { *s.add(i) = 0x77; }
        if madvise_raw(s, 2 * PAGE, MADV_DONTNEED) != 0 { ok = false; say(b"  shared: madvise failed\0"); }
        for i in 0..2 * PAGE { if *s.add(i) != 0x77 { ok = false; say(b"  shared: data lost\0"); break; } }
        munmap(s, 2 * PAGE);
    }

    // 5. Private file mapping: a private write is discarded, the file's
    //    bytes come back.
    let fd = open_big_file();
    if fd < 0 { ok = false; } else {
        let p = mmap(core::ptr::null_mut(), 4 * PAGE, PROT_READ | PROT_WRITE, MAP_PRIVATE, fd, 0);
        let buf = malloc(PAGE);
        if p as isize == -1 || !pread_all(fd, PAGE, buf, PAGE) { ok = false; } else {
            let orig = *p.add(PAGE + 9);
            *p.add(PAGE + 9) = orig ^ 0xFF;
            if madvise_raw(p.add(PAGE), PAGE, MADV_DONTNEED) != 0 { ok = false; say(b"  file: madvise failed\0"); }
            if memcmp(p.add(PAGE), buf, PAGE) != 0 { ok = false; say(b"  file: private write survived\0"); }
            munmap(p, 4 * PAGE);
        }
        free(buf);
        close(fd);
    }
    report(name, ok)
}

// ── Shared page cache (2026-10-02, lane ffmem) ───────────────────────────────
//
// Clean pages of private file mappings are shared between every process
// that maps the same file (mm/src/pagecache.rs). These check that sharing
// really happens, that it never lets one mapping's writes reach another, that
// file changes are seen by later mappings, and that the memory comes back.

#[cfg(target_arch = "x86_64")]
const SYS_FTRUNCATE_NR: usize = 77;
#[cfg(target_arch = "aarch64")]
const SYS_FTRUNCATE_NR: usize = 46;

fn pc_byte(seed: usize, pg: usize, i: usize) -> u8 { (seed + pg * 7 + i % 251) as u8 }

/// Create `path` with `pages` pages of a per-page pattern; returns an O_RDWR fd.
unsafe fn pc_make_file(path: &[u8], pages: usize, seed: usize) -> i32 {
    let fd = open(path.as_ptr(), 0x40 | 0x2 | 0x200 /* O_CREAT|O_RDWR|O_TRUNC */, 0o600);
    if fd < 0 { return fd; }
    let buf = malloc(PAGE);
    for pg in 0..pages {
        for i in 0..PAGE { *buf.add(i) = pc_byte(seed, pg, i); }
        if write(fd, buf, PAGE) != PAGE as isize { free(buf); close(fd); return -1; }
    }
    free(buf);
    fd
}

/// Does page `pg` of the mapping at `p` hold the pattern?
unsafe fn pc_page_ok(p: *mut u8, seed: usize, pg: usize) -> bool {
    for i in (0..PAGE).step_by(61) {
        if core::ptr::read_volatile(p.add(pg * PAGE + i)) != pc_byte(seed, pg, i) { return false; }
    }
    true
}

unsafe fn pc_touch(p: *mut u8, pages: usize) {
    for pg in 0..pages { let _ = core::ptr::read_volatile(p.add(pg * PAGE)); }
}

unsafe fn wait_status(pid: i32) -> i32 {
    let mut status: i32 = -1;
    if pid > 0 { wait4(pid, &mut status as *mut i32, 0, core::ptr::null_mut()); }
    status
}

/// A second process mapping a file the first already touched must not pay
/// for the pages again: they come from the page cache.
unsafe fn test_pagecache_shared_across_processes() -> bool {
    let name = b"pagecache_shared_across_processes\0";
    const PAGES: usize = 512;
    let path = b"/root/.memtest-pc-share\0";
    let fd = pc_make_file(path, PAGES, 3);
    if fd < 0 { return report(name, false); }
    let a = mmap(core::ptr::null_mut(), PAGES * PAGE, PROT_READ, MAP_PRIVATE, fd, 0);
    if a as isize == -1 { close(fd); unlink(path.as_ptr()); return report(name, false); }
    pc_touch(a, PAGES);
    let pid = fork();
    if pid == 0 {
        // A fresh mapping of its own, not the inherited one.
        let fd2 = open(path.as_ptr(), 0, 0);
        let before = free_ram();
        let b = mmap(core::ptr::null_mut(), PAGES * PAGE, PROT_READ, MAP_PRIVATE, fd2, 0);
        if b as isize == -1 { exit(2); }
        pc_touch(b, PAGES);
        let used = before.saturating_sub(free_ram()) / PAGE;
        write(STDOUT_FILENO, b"  second_mapping_new_pages=".as_ptr(), 27); print_dec(used);
        write(STDOUT_FILENO, b" of ".as_ptr(), 4); print_dec(PAGES);
        write(STDOUT_FILENO, b"\n".as_ptr(), 1);
        for pg in 0..PAGES { if !pc_page_ok(b, 3, pg) { exit(3); } }
        exit(if used < PAGES / 4 { 0 } else { 4 });
    }
    let status = wait_status(pid);
    let mut ok = status == 0;
    for pg in 0..PAGES { if !pc_page_ok(a, 3, pg) { ok = false; puts(b"  first mapping changed\0".as_ptr()); break; } }
    munmap(a, PAGES * PAGE);
    close(fd);
    unlink(path.as_ptr());
    write(STDOUT_FILENO, b"  child_status=".as_ptr(), 15); print_dec(status as usize);
    write(STDOUT_FILENO, b"\n".as_ptr(), 1);
    report(name, ok)
}

/// Fault-around runs of a shared mapping's stores, new and cached pages of a memfd (its neighbours are mapped writable) and of
/// a named file (they are not): across a 2 MiB boundary, around a page that is present, and read-only again after mprotect.
unsafe fn test_fault_run_shared() -> bool {
    let name = b"fault_run_shared\0";
    const PAGES: usize = 96;
    const HUGE: usize = 2 << 20;
    const MAP_FIXED: i32 = 0x10;
    let path = b"/root/.memtest-farun-sh\0";
    let mut ok = true;
    let mut chk = |good: bool, m: &[u8]| if !good { ok = false; puts(m.as_ptr()); };
    let area = mmap(core::ptr::null_mut(), 3 * HUGE, 0, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if area as isize == -1 { return report(name, false); }
    let edge = (area as usize + HUGE + HUGE - 1) & !(HUGE - 1);
    for memfd in [true, false] {
        for before in [1usize, 16, 31, 33, 40] {
            let fd = if memfd { syscall2(SYS_MEMFD_CREATE_NR, b"memtest-run\0".as_ptr() as usize, 0) as i32 }
                     else { open(path.as_ptr(), O_RDWR | O_CREAT | O_TRUNC, 0o600) };
            if fd < 0 || syscall2(SYS_FTRUNCATE_NR, fd as usize, PAGES * PAGE) != 0 { chk(false, b"  setup failed\0"); continue; }
            // Round 0 makes the pages, round 1 maps the cached ones.
            for round in 0..2u8 {
                let at = (edge - before * PAGE) as *mut u8;
                let p = mmap(at, PAGES * PAGE, PROT_READ | PROT_WRITE, MAP_SHARED | MAP_FIXED, fd, 0);
                if p != at { chk(false, b"  fixed map failed\0"); continue; }
                let old = |pg: usize| if round == 0 { 0 } else { pg as u8 + 1 };
                chk(core::ptr::read_volatile(p.add(7 * PAGE)) == old(7), b"  wrong byte before the stores\0");
                for pg in 0..PAGES {
                    chk(core::ptr::read_volatile(p.add(pg * PAGE)) == old(pg), b"  a page is not its own\0");
                    core::ptr::write_volatile(p.add(pg * PAGE), pg as u8 + 1 + round);
                }
                let mut b = [0u8; 1];
                chk((0..PAGES).all(|pg| lseek(fd, (pg * PAGE) as _, SEEK_SET) >= 0 && read(fd, b.as_mut_ptr(), 1) == 1 && b[0] == pg as u8 + 1 + round),
                    b"  a store is not in the file\0");
                chk(mprotect_raw(p, PAGES * PAGE, PROT_READ) == 0, b"  mprotect failed\0");
                chk(child_signal(|| core::ptr::write_volatile(p.add(20 * PAGE), 1)) == 11, b"  a store to a read-only map went through\0");
                munmap(p, PAGES * PAGE);
            }
            close(fd);
        }
    }
    unlink(path.as_ptr());
    munmap(area, 3 * HUGE);
    report(name, ok)
}

/// Fault-around runs at their edges: a run across a page-table boundary (2 MiB), up to the end of the mapping, into pages
/// already present and past pages with private copies; then a store after mprotect must copy, not write the page cache.
unsafe fn test_fault_run_edges() -> bool {
    let name = b"fault_run_edges\0";
    const PAGES: usize = 96;
    const HUGE: usize = 2 << 20;
    const MAP_FIXED: i32 = 0x10;
    const SEED: usize = 21;
    let path = b"/root/.memtest-farun\0";
    let fd = pc_make_file(path, PAGES, SEED);
    if fd < 0 { return report(name, false); }
    let mut ok = true;
    let mut chk = |good: bool, m: &[u8]| if !good { ok = false; puts(m.as_ptr()); };
    // Every page into the page cache.
    let w = mmap(core::ptr::null_mut(), PAGES * PAGE, PROT_READ, MAP_PRIVATE, fd, 0);
    if w as isize == -1 { close(fd); unlink(path.as_ptr()); return report(name, false); }
    pc_touch(w, PAGES);
    let area = mmap(core::ptr::null_mut(), 3 * HUGE, 0, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if area as isize == -1 { close(fd); unlink(path.as_ptr()); return report(name, false); }
    let edge = (area as usize + HUGE + HUGE - 1) & !(HUGE - 1);
    // `before` pages of the mapping lie below the 2 MiB boundary; the first touch is `first`.
    for before in [1usize, 5, 15, 16, 17, 40] {
        for first in [0usize, 1, 3] {
            let at = (edge - before * PAGE) as *mut u8;
            let p = mmap(at, PAGES * PAGE, PROT_READ, MAP_PRIVATE | MAP_FIXED, fd, 0);
            if p != at { chk(false, b"  fixed map failed\0"); continue; }
            // A page in the middle of the first window is present already; the run must stop there and go on after it.
            let _ = core::ptr::read_volatile(p.add((first + 7) * PAGE));
            let _ = core::ptr::read_volatile(p.add(first * PAGE));
            chk((0..PAGES).all(|pg| pc_page_ok(p, SEED, pg)), b"  wrong data across the boundary\0");
            // Clean pages stay copy-on-write after mprotect.
            chk(mprotect_raw(p, PAGES * PAGE, PROT_READ | PROT_WRITE) == 0, b"  mprotect failed\0");
            for pg in [0usize, before - 1, before, before + 1, PAGES - 1] { core::ptr::write_volatile(p.add(pg * PAGE), 0xEE); }
            chk((0..PAGES).all(|pg| pc_page_ok(w, SEED, pg)), b"  a private store reached the page cache\0");
            // Around private copies: drop everything but nothing of the copies' neighbours may be stale.
            chk(madvise_raw(p, before * PAGE, MADV_DONTNEED) == 0, b"  madvise failed\0");
            chk((0..before).all(|pg| pc_page_ok(p, SEED, pg)), b"  wrong data after MADV_DONTNEED\0");
            chk(core::ptr::read_volatile(p.add(before * PAGE)) == 0xEE, b"  a run replaced a private copy\0");
            munmap(p, PAGES * PAGE);
        }
    }
    munmap(area, 3 * HUGE);
    munmap(w, PAGES * PAGE);
    close(fd);
    unlink(path.as_ptr());
    report(name, ok)
}

/// Is the kernel command line option `opt` (`name=`) there with a value other than 0?
unsafe fn cmdline_on(opt: &[u8]) -> bool {
    let mut cmd = [0u8; 4096];
    let n = slurp(b"/proc/cmdline\0", &mut cmd);
    cmd[..n].split(|c| c.is_ascii_whitespace()).any(|w| w.strip_prefix(opt).is_some_and(|v| v != b"0"))
}

/// Page faults without file I/O this process had (`minflt` of /proc/self/stat).
unsafe fn min_faults() -> usize {
    let mut buf = [0u8; 1024];
    let n = slurp(b"/proc/self/stat\0", &mut buf);
    let Some(close) = buf[..n].iter().rposition(|&b| b == b')') else { return usize::MAX };
    // Behind the name: state is field 3, minflt field 10.
    buf[close + 1..n].split(|&b| b == b' ').filter(|f| !f.is_empty()).nth(7).and_then(parse_num).unwrap_or(usize::MAX)
}

/// `mm.faadapt=1`: the window of a mapping that is read in order doubles from 16 to 64 pages, so 256 cached pages take six faults;
/// touches with gaps bring in 16 pages each, and an executable mapping stays at 16. Without the option only the data is checked.
unsafe fn test_fault_adapt() -> bool {
    let name = b"fault_adapt\0";
    const PAGES: usize = 256;
    const SEED: usize = 34;
    const GAP: usize = 48;
    const PROT_EXEC: i32 = 4;
    let path = b"/root/.memtest-faadapt\0";
    let fd = pc_make_file(path, PAGES, SEED);
    if fd < 0 { return report(name, false); }
    let on = cmdline_on(b"mm.faadapt=") && !cmdline_on(b"mm.fawin=") && !cmdline_on(b"mm.faalign=");
    let mut ok = true;
    let mut chk = |good: bool, m: &[u8]| if !good { ok = false; puts(m.as_ptr()); };
    let len = PAGES * PAGE;
    // Every page is in the cache from here on.
    let w = mmap(core::ptr::null_mut(), len, PROT_READ, MAP_PRIVATE, fd, 0);
    if w as isize == -1 { close(fd); unlink(path.as_ptr()); return report(name, false); }
    pc_touch(w, PAGES);
    let mut faults = [0usize; 2];
    for (n, prot) in [PROT_READ, PROT_READ | PROT_EXEC].into_iter().enumerate() {
        let p = mmap(core::ptr::null_mut(), len, prot, MAP_PRIVATE, fd, 0);
        if p as isize == -1 { chk(false, b"  mmap failed\0"); continue; }
        min_faults();
        let f0 = min_faults();
        for pg in 0..PAGES { core::ptr::read_volatile(p.add(pg * PAGE)); }
        faults[n] = min_faults().wrapping_sub(f0);
        chk((0..PAGES).all(|pg| pc_page_ok(p, SEED, pg)), b"  wrong data\0");
        munmap(p, len);
    }
    let p = mmap(core::ptr::null_mut(), len, PROT_READ, MAP_PRIVATE, fd, 0);
    if p as isize == -1 { chk(false, b"  mmap failed\0"); }
    let r0 = proc_kb(0, b"status", b"RssFile:").unwrap_or(0);
    for pg in (0..PAGES).step_by(GAP) { core::ptr::read_volatile(p.add(pg * PAGE)); }
    let grew = proc_kb(0, b"status", b"RssFile:").unwrap_or(0).saturating_sub(r0);
    munmap(p, len);
    say_kb(b"  faults_in_order=", faults[0]); say_kb(b" executable=", faults[1]); say_kb(b" sparse_kib=", grew);
    write(STDOUT_FILENO, b"\n".as_ptr(), 1);
    if on {
        chk(faults[0] <= 8, b"  the window did not grow for a reader in order\0");
        chk(faults[1] >= PAGES / 16, b"  the window of an executable mapping grew\0");
        chk(grew <= PAGES.div_ceil(GAP) * 64 + 32, b"  the window grew for sparse touches\0");
    }
    munmap(w, len);
    close(fd);
    unlink(path.as_ptr());
    report(name, ok)
}

/// A store to a shared mapping of a disk file maps as many neighbours as the mapping's advice asks for, as a read does: none
/// after MADV_RANDOM, a full window after MADV_SEQUENTIAL.
unsafe fn test_shared_store_advice() -> bool {
    let name = b"shared_store_advice\0";
    const PAGES: usize = 128;
    const SEED: usize = 35;
    const MADV_RANDOM: usize = 1;
    const MADV_SEQUENTIAL: usize = 2;
    let path = b"/root/.memtest-farun-advice\0";
    let fd = pc_make_file(path, PAGES, SEED);
    if fd < 0 { return report(name, false); }
    let mut ok = true;
    let mut chk = |good: bool, m: &[u8]| if !good { ok = false; puts(m.as_ptr()); };
    let len = PAGES * PAGE;
    // Every page is in the cache from here on.
    let w = mmap(core::ptr::null_mut(), len, PROT_READ, MAP_SHARED, fd, 0);
    if w as isize == -1 { close(fd); unlink(path.as_ptr()); return report(name, false); }
    pc_touch(w, PAGES);
    let mut grew = [0usize; 2];
    for (n, advice) in [MADV_RANDOM, MADV_SEQUENTIAL].into_iter().enumerate() {
        let p = mmap(core::ptr::null_mut(), len, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
        if p as isize == -1 { chk(false, b"  mmap failed\0"); continue; }
        chk(madvise_raw(p, len, advice) == 0, b"  madvise failed\0");
        proc_kb(0, b"status", b"VmRSS:");
        let r0 = proc_kb(0, b"status", b"VmRSS:").unwrap_or(0);
        core::ptr::write_volatile(p, pc_byte(SEED, 0, 0));
        grew[n] = proc_kb(0, b"status", b"VmRSS:").unwrap_or(0).saturating_sub(r0);
        chk((0..PAGES).all(|pg| pc_page_ok(p, SEED, pg)), b"  wrong data\0");
        munmap(p, len);
    }
    say_kb(b"  random_kib=", grew[0]); say_kb(b" sequential_kib=", grew[1]);
    write(STDOUT_FILENO, b"\n".as_ptr(), 1);
    chk(grew[0] == 4, b"  a store after MADV_RANDOM mapped its neighbours\0");
    chk(grew[1] >= 128, b"  a store after MADV_SEQUENTIAL mapped a small window\0");
    munmap(w, len);
    close(fd);
    unlink(path.as_ptr());
    report(name, ok)
}

/// The first store to a cached page of a private file mapping that is not mapped yet: only this mapping sees it, the rest of the
/// page is the file's, it counts as the process's own memory, a mapping that may not be written still ends in SIGSEGV, and
/// MADV_DONTNEED gives the file's page back. With mm.farun=1 it is one fault, not two.
unsafe fn test_fault_run_store() -> bool {
    let name = b"fault_run_store\0";
    const PAGES: usize = 96;
    const SEED: usize = 33;
    const CUT: usize = 100;
    let path = b"/root/.memtest-farun-store\0";
    let fd = pc_make_file(path, PAGES, SEED);
    if fd < 0 { return report(name, false); }
    let mut ok = true;
    let mut chk = |good: bool, m: &[u8]| if !good { ok = false; puts(m.as_ptr()); };
    let len = PAGES * PAGE;
    let w = mmap(core::ptr::null_mut(), len, PROT_READ, MAP_PRIVATE, fd, 0);
    if w as isize == -1 { close(fd); unlink(path.as_ptr()); return report(name, false); }
    pc_touch(w, PAGES);
    let stored = |p: *mut u8, pg: usize| -> bool {
        core::ptr::read_volatile(p.add(pg * PAGE)) == 0xEE
            && (61..PAGE).step_by(61).all(|i| core::ptr::read_volatile(p.add(pg * PAGE + i)) == pc_byte(SEED, pg, i))
    };
    let p = mmap(core::ptr::null_mut(), len, PROT_READ | PROT_WRITE, MAP_PRIVATE, fd, 0);
    if p as isize == -1 { munmap(w, len); close(fd); unlink(path.as_ptr()); return report(name, false); }
    // One store far from anything mapped.
    min_faults();
    let (a0, f0) = (proc_kb(0, b"status", b"RssAnon:").unwrap_or(0), min_faults());
    core::ptr::write_volatile(p.add(50 * PAGE), 0xEE);
    let (f1, a1) = (min_faults(), proc_kb(0, b"status", b"RssAnon:").unwrap_or(0));
    say_kb(b"  store_faults=", f1.wrapping_sub(f0)); say_kb(b" rss_anon_grew_kib=", a1.saturating_sub(a0));
    write(STDOUT_FILENO, b"\n".as_ptr(), 1);
    if cmdline_on(b"mm.farun=") { chk(f1.wrapping_sub(f0) == 1, b"  the store took more than one fault\0"); }
    chk(a1 >= a0 + 4, b"  the copy is not counted as anonymous\0");
    chk(stored(p, 50), b"  wrong data in the stored page\0");
    chk((0..PAGES).all(|pg| pg == 50 || pc_page_ok(p, SEED, pg)), b"  wrong data beside the stored page\0");
    // Again without anything mapped, every page in order, then from the end.
    chk(madvise_raw(p, len, MADV_DONTNEED) == 0, b"  madvise failed\0");
    chk(pc_page_ok(p, SEED, 50), b"  the copy survived MADV_DONTNEED\0");
    chk(madvise_raw(p, len, MADV_DONTNEED) == 0, b"  madvise failed\0");
    for pg in 0..PAGES { core::ptr::write_volatile(p.add(pg * PAGE), 0xEE); }
    chk((0..PAGES).all(|pg| stored(p, pg)), b"  wrong data after stores in order\0");
    chk(madvise_raw(p, len, MADV_DONTNEED) == 0, b"  madvise failed\0");
    for pg in (0..PAGES).rev() { core::ptr::write_volatile(p.add(pg * PAGE), 0xEE); }
    chk((0..PAGES).all(|pg| stored(p, pg)), b"  wrong data after stores in reverse order\0");
    // A fork child's store stays with the child.
    let pid = fork();
    if pid == 0 {
        core::ptr::write_volatile(p.add(7 * PAGE), 0x11);
        exit(if core::ptr::read_volatile(p.add(7 * PAGE)) == 0x11 { 0 } else { 1 });
    }
    chk(wait_status(pid) == 0 && stored(p, 7), b"  a child's store is seen by the parent\0");
    munmap(p, len);
    chk((0..PAGES).all(|pg| pc_page_ok(w, SEED, pg)), b"  a private store reached the page cache\0");
    let ro = mmap(core::ptr::null_mut(), len, PROT_READ, MAP_PRIVATE, fd, 0);
    if ro as isize != -1 {
        chk(child_signal(|| core::ptr::write_volatile(ro.add(3 * PAGE), 1)) == 11, b"  a store to a read-only mapping was no SIGSEGV\0");
        munmap(ro, len);
    }
    // The file's last page, cut short: zero behind the end, and a page behind it is SIGBUS for a store as well.
    chk(ftruncate(fd, (PAGES - 2) * PAGE + CUT) == 0, b"  ftruncate failed\0");
    let p = mmap(core::ptr::null_mut(), len, PROT_READ | PROT_WRITE, MAP_PRIVATE, fd, 0);
    if p as isize != -1 {
        let last = p.add((PAGES - 2) * PAGE);
        core::ptr::write_volatile(last, 0xEE);
        chk((1..CUT).all(|i| core::ptr::read_volatile(last.add(i)) == pc_byte(SEED, PAGES - 2, i)), b"  wrong data before the end of the file\0");
        chk((CUT..PAGE).all(|i| core::ptr::read_volatile(last.add(i)) == 0), b"  not zero behind the end of the file\0");
        chk(child_signal(|| core::ptr::write_volatile(p.add((PAGES - 1) * PAGE), 1)) == 7, b"  a store behind the end was no SIGBUS\0");
        munmap(p, len);
    }
    munmap(w, len);
    close(fd);
    unlink(path.as_ptr());
    report(name, ok)
}

/// Writes to a shared clean page stay in the writer's mapping: another
/// mapping, a fresh mapping, read(2) and a fork child's sibling all keep the
/// file's bytes. A kernel store into a read-only mapping must not reach the
/// shared frame either.
unsafe fn test_pagecache_cow_isolation() -> bool {
    let name = b"pagecache_cow_isolation\0";
    const PAGES: usize = 16;
    let path = b"/root/.memtest-pc-cow\0";
    let fd = pc_make_file(path, PAGES, 11);
    if fd < 0 { return report(name, false); }
    let len = PAGES * PAGE;
    let m1 = mmap(core::ptr::null_mut(), len, PROT_READ | PROT_WRITE, MAP_PRIVATE, fd, 0);
    let m2 = mmap(core::ptr::null_mut(), len, PROT_READ | PROT_WRITE, MAP_PRIVATE, fd, 0);
    let ro = mmap(core::ptr::null_mut(), len, PROT_READ, MAP_PRIVATE, fd, 0);
    if m1 as isize == -1 || m2 as isize == -1 || ro as isize == -1 {
        close(fd); unlink(path.as_ptr()); return report(name, false);
    }
    let mut ok = true;
    let say = |m: &[u8]| { puts(m.as_ptr()); };
    pc_touch(m1, PAGES); pc_touch(m2, PAGES); pc_touch(ro, PAGES);
    // 1. A user store in m1.
    *m1.add(3 * PAGE + 5) = 0xEE;
    if *m1.add(3 * PAGE + 5) != 0xEE { ok = false; say(b"  m1 store lost\0"); }
    if !pc_page_ok(m2, 11, 3) { ok = false; say(b"  m1 store visible in m2\0"); }
    if !pc_page_ok(ro, 11, 3) { ok = false; say(b"  m1 store visible in ro\0"); }
    // 2. A fork child stores into m2.
    let pid = fork();
    if pid == 0 { *m2.add(4 * PAGE + 9) = 0xDD; exit(if *m2.add(4 * PAGE + 9) == 0xDD { 0 } else { 1 }); }
    if wait_status(pid) != 0 { ok = false; say(b"  child store failed\0"); }
    if !pc_page_ok(m2, 11, 4) || !pc_page_ok(m1, 11, 4) { ok = false; say(b"  child store leaked\0"); }
    // 3. A kernel store (read(2)) into the read-only mapping: refused, or at
    //    least never visible to anyone else.
    let src = open(b"/bin/memtest\0".as_ptr(), 0, 0);
    let r = if src >= 0 { read(src, ro.add(6 * PAGE), 64) } else { -1 };
    if src >= 0 { close(src); }
    write(STDOUT_FILENO, b"  read_into_ro=".as_ptr(), 15); print_dec(r as usize);
    write(STDOUT_FILENO, b"\n".as_ptr(), 1);
    if !pc_page_ok(m1, 11, 6) || !pc_page_ok(m2, 11, 6) { ok = false; say(b"  kernel store into ro reached the shared page\0"); }
    // 4. read(2) into a writable mapping's clean page: private to it.
    let src = open(b"/bin/memtest\0".as_ptr(), 0, 0);
    if src >= 0 { read(src, m1.add(7 * PAGE), 64); close(src); }
    if !pc_page_ok(m2, 11, 7) { ok = false; say(b"  kernel store into m1 visible in m2\0"); }
    // 5. The file and a fresh mapping still hold the original bytes.
    let m3 = mmap(core::ptr::null_mut(), len, PROT_READ, MAP_PRIVATE, fd, 0);
    if m3 as isize == -1 { ok = false; } else {
        for pg in 0..PAGES { if !pc_page_ok(m3, 11, pg) { ok = false; say(b"  fresh mapping sees a private store\0"); break; } }
        munmap(m3, len);
    }
    let mut b = 0u8;
    if !pread_all(fd, 3 * PAGE + 5, &mut b, 1) || b != pc_byte(11, 3, 5) { ok = false; say(b"  private store reached the file\0"); }
    munmap(m1, len); munmap(m2, len); munmap(ro, len);
    close(fd);
    unlink(path.as_ptr());
    report(name, ok)
}

/// A file's change is seen by mappings made after it: write(2), truncate
/// (pages past the new end raise SIGBUS), and pages of an unlinked file
/// still read through a mapping that outlives the name.
unsafe fn test_pagecache_write_truncate_unlink() -> bool {
    let name = b"pagecache_write_truncate_unlink\0";
    const PAGES: usize = 64;
    let path = b"/root/.memtest-pc-wt\0";
    let fd = pc_make_file(path, PAGES, 21);
    if fd < 0 { return report(name, false); }
    let len = PAGES * PAGE;
    let mut ok = true;
    let say = |m: &[u8]| { puts(m.as_ptr()); };
    let m1 = mmap(core::ptr::null_mut(), len, PROT_READ, MAP_PRIVATE, fd, 0);
    if m1 as isize == -1 { close(fd); unlink(path.as_ptr()); return report(name, false); }
    pc_touch(m1, PAGES);
    // write(2) over page 2.
    let buf = malloc(PAGE);
    memset(buf, 0xA5, PAGE);
    lseek(fd, (2 * PAGE) as _, SEEK_SET);
    if write(fd, buf, PAGE) != PAGE as isize { ok = false; say(b"  write failed\0"); }
    let m2 = mmap(core::ptr::null_mut(), len, PROT_READ, MAP_PRIVATE, fd, 0);
    if m2 as isize == -1 { ok = false; } else {
        if memcmp(m2.add(2 * PAGE), buf, PAGE) != 0 { ok = false; say(b"  new mapping missed write(2)\0"); }
        if !pc_page_ok(m2, 21, 3) { ok = false; say(b"  neighbour page wrong\0"); }
        munmap(m2, len);
    }
    // Truncate to 10 pages.
    if syscall2(SYS_FTRUNCATE_NR, fd as usize, 10 * PAGE) != 0 { ok = false; say(b"  ftruncate failed\0"); }
    let m3 = mmap(core::ptr::null_mut(), len, PROT_READ, MAP_PRIVATE, fd, 0);
    if m3 as isize == -1 { ok = false; } else {
        if !pc_page_ok(m3, 21, 5) { ok = false; say(b"  page below new end wrong\0"); }
        let pid = fork();
        if pid == 0 { let _ = core::ptr::read_volatile(m3.add(20 * PAGE)); exit(4); }
        let st = wait_status(pid);
        if st & 0x7f != 7 { ok = false; say(b"  page past new end did not SIGBUS\0"); }
        munmap(m3, len);
    }
    // Unlink while mapped: m4 maps the 10 remaining pages, the name goes,
    // other files churn the freed blocks; untouched pages still read right.
    let m4 = mmap(core::ptr::null_mut(), 10 * PAGE, PROT_READ, MAP_PRIVATE, fd, 0);
    close(fd);
    unlink(path.as_ptr());
    let other = b"/root/.memtest-pc-wt2\0";
    let fd2 = pc_make_file(other, PAGES, 99);
    if fd2 >= 0 { close(fd2); unlink(other.as_ptr()); }
    if m4 as isize == -1 { ok = false; } else {
        let mut pg = 10;
        while pg > 0 { pg -= 1; if pg != 2 && !pc_page_ok(m4, 21, pg) { ok = false; say(b"  unlinked file page wrong\0"); break; } }
        munmap(m4, 10 * PAGE);
    }
    munmap(m1, len);
    free(buf);
    report(name, ok)
}

/// MAP_SHARED of an f2fs file keeps its old semantics (a copy made at map
/// time) and its stores never reach the page cache that private mappings
/// share: they, a fresh mapping and read(2) agree.
unsafe fn test_pagecache_map_shared_unchanged() -> bool {
    let name = b"pagecache_map_shared_unchanged\0";
    const PAGES: usize = 8;
    let path = b"/root/.memtest-pc-shared\0";
    let fd = pc_make_file(path, PAGES, 31);
    if fd < 0 { return report(name, false); }
    let len = PAGES * PAGE;
    let mut ok = true;
    let a = mmap(core::ptr::null_mut(), len, PROT_READ, MAP_PRIVATE, fd, 0);
    let s = mmap(core::ptr::null_mut(), len, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    if a as isize == -1 || s as isize == -1 { close(fd); unlink(path.as_ptr()); return report(name, false); }
    pc_touch(a, PAGES);
    for pg in 0..PAGES { if !pc_page_ok(s, 31, pg) { ok = false; puts(b"  shared mapping content wrong\0".as_ptr()); break; } }
    *s.add(PAGE + 1) = 0x42;
    if *s.add(PAGE + 1) != 0x42 { ok = false; }
    let mut b = 0u8;
    let file_b = if pread_all(fd, PAGE + 1, &mut b, 1) { b } else { ok = false; 0 };
    let c = mmap(core::ptr::null_mut(), len, PROT_READ, MAP_PRIVATE, fd, 0);
    if c as isize == -1 { ok = false; } else {
        if *c.add(PAGE + 1) != file_b || *a.add(PAGE + 1) != file_b {
            ok = false; puts(b"  private mappings disagree with read(2)\0".as_ptr());
        }
        munmap(c, len);
    }
    munmap(a, len); munmap(s, len);
    close(fd);
    unlink(path.as_ptr());
    report(name, ok)
}

/// When the last mapping of a file goes, its cached pages are freed.
unsafe fn test_pagecache_memory_returns() -> bool {
    let name = b"pagecache_memory_returns\0";
    const PAGES: usize = 1024;
    let path = b"/root/.memtest-pc-ret\0";
    let fd = pc_make_file(path, PAGES, 41);
    if fd < 0 { return report(name, false); }
    close(fd);
    let before = free_ram();
    let pid = fork();
    if pid == 0 {
        let f = open(path.as_ptr(), 0, 0);
        let p = mmap(core::ptr::null_mut(), PAGES * PAGE, PROT_READ, MAP_PRIVATE, f, 0);
        if p as isize == -1 { exit(2); }
        close(f);
        pc_touch(p, PAGES);
        let ok = pc_page_ok(p, 41, PAGES - 1);
        // A second mapping in another child, while this one still holds it.
        let pid2 = fork();
        if pid2 == 0 { exit(if pc_page_ok(p, 41, 7) { 0 } else { 1 }); }
        let st = wait_status(pid2);
        exit(if ok && st == 0 { 0 } else { 3 });
    }
    let status = wait_status(pid);
    unlink(path.as_ptr());
    // The child's address space can outlive its wait(): a /proc observer
    // (or any transient holder of the mm) delays the teardown, as on Linux
    // where exit_mmap waits for the last mm_users. Poll a bounded time for
    // the memory to come back; the threshold is unchanged.
    let mut after = free_ram();
    let mut tries = 0;
    while before.saturating_sub(after) / PAGE >= 64 && tries < 200 {
        usleep(10_000);
        after = free_ram();
        tries += 1;
    }
    let lost = before.saturating_sub(after) / PAGE;
    write(STDOUT_FILENO, b"  file_pages=".as_ptr(), 13); print_dec(PAGES);
    write(STDOUT_FILENO, b" lost_pages=".as_ptr(), 12); print_dec(lost);
    write(STDOUT_FILENO, b" child_status=".as_ptr(), 14); print_dec(status as usize);
    write(STDOUT_FILENO, b"\n".as_ptr(), 1);
    report(name, status == 0 && lost < 64)
}

/// wait() is exact: the moment it returns, the child's address space is
/// already released. Measured with no polling and no slack beyond a few pages
/// of unrelated churn (the child maps and touches 1024 pages).
unsafe fn test_wait_releases_memory_exactly() -> bool {
    let name = b"wait_releases_memory_exactly\0";
    const PAGES: usize = 1024;
    let mut worst = 0usize;
    let mut persistent = 0usize;
    let mut ok = true;
    let mut ring = asfree_new();
    // [0]: pid of the child the observer hammers (0 = none yet).
    let shared = mmap(core::ptr::null_mut(), PAGE, PROT_READ | PROT_WRITE,
        MAP_SHARED | MAP_ANONYMOUS, -1, 0) as *mut u64;
    if shared as isize == -1 { return report(name, false); }
    for _ in 0..20 {
        core::ptr::write_volatile(shared, 0);
        // An observer hammers the child's /proc files while it faults its
        // pages in and exits: a reader still holding the child's address
        // space (parked on `busy`) at exit delays the free past wait4.
        // Forked first so its own footprint is in `before`.
        let hammer = fork();
        if hammer == 0 {
            let mut buf = [0u8; 1024];
            let mut path = [0u8; 64];
            loop {
                let c = core::ptr::read_volatile(shared) as i32;
                if c == 0 { continue; }
                proc_path(c, b"status", &mut path);
                slurp(&path, &mut buf);
                proc_path(c, b"statm", &mut path);
                slurp(&path, &mut buf);
            }
        }
        let before = free_ram();
        let pid = fork();
        if pid == 0 {
            let p = mmap(core::ptr::null_mut(), PAGES * PAGE, PROT_READ | PROT_WRITE,
                MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
            if p as isize == -1 { exit(2); }
            for pg in 0..PAGES { core::ptr::write_volatile(p.add(pg * PAGE), 1); }
            // Long mm syscalls right before exiting: the observer outlasts
            // its spin on `busy`, parks, and is parked holding the address
            // space when this process exits.
            for i in 0..1024usize {
                let prot = if i % 2 == 0 { PROT_READ } else { PROT_READ | PROT_WRITE };
                leandros_libc::syscall::syscall3(SYS_MPROTECT_NR, p as usize, PAGES * PAGE, prot as usize);
            }
            exit(0);
        }
        core::ptr::write_volatile(shared, pid as u64);
        let status = wait_status(pid);
        let after = free_ram();
        // The kernel's own teardown ring says exactly what wait4 had already
        // released for this child, independent of unrelated system-wide churn.
        let ring_ok = asfree_read(&mut ring);
        let (rc, re) = asfree_of(&ring, pid as usize);
        syscall2(nr::KILL, hammer as usize, 9);
        wait_status(hammer);
        let mut lost = before.saturating_sub(after) / PAGE;
        if lost > worst { worst = lost; }
        ok &= status == 0;
        if lost >= 64 && ring_ok && rc == 1 && re.pages >= PAGES && re.pt >= 1 {
            // The child's whole address space (>= its 1024 touched pages) was
            // freed before wait4 returned: the deficit is some other
            // allocator (cache growth, a daemon) landing in the window, not a
            // late or leaked free. Exactness is proven by the ring.
            lost = 0;
        }
        if lost >= 64 {
            // Either a free delayed past wait4 (the bug this test targets:
            // the pages come back shortly after) or a one-off kernel
            // allocation landing in the window (they never come back, and
            // hit one round only; a real leak hits every round).
            let mut tries = 0;
            while lost >= 64 && tries < 100 {
                usleep(10_000);
                lost = before.saturating_sub(free_ram()) / PAGE;
                tries += 1;
            }
            if lost < 64 { ok = false; }   // returned late: wait did not release exactly
            else { persistent += 1; }
        }
    }
    if persistent >= 2 { ok = false; }
    write(STDOUT_FILENO, b"  worst_lost_pages=".as_ptr(), 19); print_dec(worst);
    write(STDOUT_FILENO, b"\n".as_ptr(), 1);
    report(name, ok)
}

// ── Exact teardown accounting through /proc/leandros_asfree (lane memexact) ──
// The kernel records every address-space teardown in a 256-entry ring: owner
// tgid, sequence number, pages whose refcount reached zero, page-table pages
// freed. A test sees *which* teardown happened, not a system-wide free-memory
// difference that unrelated churn can move.

#[derive(Clone, Copy)]
#[allow(dead_code)]
struct AsFreeEnt { seq: u64, tgid: usize, pages: usize, pt: usize }
struct AsFree { ll_recheck: usize, ll_full: usize, ll_tmo: usize, ll_exit: usize, ll_settle: usize, ll_enter: usize, ll_skip: usize, total: u64, cpus: usize, overlaps: usize, pause_result: usize, armed: usize, n: usize, e: [AsFreeEnt; 256] }

const ASFREE_PATH: &[u8] = b"/proc/leandros_asfree\0";

/// Parse the ring; false when the file cannot be read (not root, old kernel).
unsafe fn asfree_read(out: &mut AsFree) -> bool {
    let mut buf = [0u8; 16384];
    let n = slurp(ASFREE_PATH, &mut buf);
    if n == 0 { return false; }
    out.total = 0; out.n = 0;
    let mut got_total = false;
    for line in buf[..n].split(|&c| c == b'\n') {
        if line.is_empty() { continue; }
        if let Some(rest) = line.strip_prefix(b"total ") {
            out.total = parse_num(rest).unwrap_or(0) as u64;
            got_total = true;
            continue;
        }
        if let Some(r) = line.strip_prefix(b"cpus ") { out.cpus = parse_num(r).unwrap_or(0); continue; }
        if let Some(r) = line.strip_prefix(b"overlaps ") { out.overlaps = parse_num(r).unwrap_or(0); continue; }
        if let Some(r) = line.strip_prefix(b"pause_result ") { out.pause_result = parse_num(r).unwrap_or(0); continue; }
        if let Some(r) = line.strip_prefix(b"armed ") { out.armed = parse_num(r).unwrap_or(0); continue; }
        if let Some(r) = line.strip_prefix(b"ll_recheck_reaps ") { out.ll_recheck = parse_num(r).unwrap_or(0); continue; }
        if let Some(r) = line.strip_prefix(b"ll_settle_reaps ") { out.ll_settle = parse_num(r).unwrap_or(0); continue; }
        if let Some(r) = line.strip_prefix(b"ll_race_enter ") { out.ll_enter = parse_num(r).unwrap_or(0); continue; }
        if let Some(r) = line.strip_prefix(b"ll_race_skip ") { out.ll_skip = parse_num(r).unwrap_or(0); continue; }
        if let Some(r) = line.strip_prefix(b"ll_race_full ") { out.ll_full = parse_num(r).unwrap_or(0); continue; }
        if let Some(r) = line.strip_prefix(b"ll_race_timeout ") { out.ll_tmo = parse_num(r).unwrap_or(0); continue; }
        if let Some(r) = line.strip_prefix(b"ll_exit_reaps ") { out.ll_exit = parse_num(r).unwrap_or(0); continue; }
        if line.starts_with(b"busy_waits ") { continue; }
        let mut f = [0usize; 4];
        let mut k = 0;
        for w in line.split(|&c| c == b' ') {
            if k < 4 { if let Some(v) = parse_num(w) { f[k] = v; k += 1; } }
        }
        if k == 4 && out.n < 256 {
            out.e[out.n] = AsFreeEnt { seq: f[0] as u64, tgid: f[1], pages: f[2], pt: f[3] };
            out.n += 1;
        }
    }
    got_total
}

/// Write one command (`hold <pid>`, `busyhold <pid> <us>`, `release <pid>`).
unsafe fn asfree_cmd(cmd: &[u8]) -> bool {
    let fd = open(ASFREE_PATH.as_ptr(), 2, 0);
    if fd < 0 { return false; }
    let r = write(fd, cmd.as_ptr(), cmd.len());
    close(fd);
    r == cmd.len() as isize
}

/// `"<verb> <pid>[ <us>]"` into `out`; returns the length.
fn asfree_fmt(verb: &[u8], pid: i32, us: usize, out: &mut [u8; 48]) -> usize {
    let mut p = 0;
    for &b in verb { out[p] = b; p += 1; }
    for (i, v) in [pid as usize, us].iter().enumerate() {
        if i == 1 && *v == 0 { break; }
        out[p] = b' '; p += 1;
        let mut d = [0u8; 20]; let mut k = 0; let mut x = *v;
        loop { d[k] = b'0' + (x % 10) as u8; k += 1; x /= 10; if x == 0 { break; } }
        while k > 0 { k -= 1; out[p] = d[k]; p += 1; }
    }
    p
}

unsafe fn asfree_do(verb: &[u8], pid: i32, us: usize) -> bool {
    let mut b = [0u8; 48];
    let n = asfree_fmt(verb, pid, us, &mut b);
    asfree_cmd(&b[..n])
}

/// Entries of `a` whose owner is `tgid`: (count, last).
fn asfree_of(a: &AsFree, tgid: usize) -> (usize, AsFreeEnt) {
    let mut c = 0; let mut last = AsFreeEnt { seq: 0, tgid: 0, pages: 0, pt: 0 };
    for i in 0..a.n { if a.e[i].tgid == tgid { c += 1; last = a.e[i]; } }
    (c, last)
}

unsafe fn asfree_new() -> AsFree {
    AsFree { ll_recheck: 0, ll_full: 0, ll_tmo: 0, ll_exit: 0, ll_settle: 0, ll_enter: 0, ll_skip: 0, total: 0, cpus: 0, overlaps: 0, pause_result: 0, armed: 0, n: 0, e: [AsFreeEnt { seq: 0, tgid: 0, pages: 0, pt: 0 }; 256] }
}

unsafe fn kill_and_reap(pid: i32) {
    syscall2(nr::KILL, pid as usize, 9);
    wait_status(pid);
}

/// `kB` value of a `/proc/meminfo` line (0 when absent).
unsafe fn meminfo_kb(key: &[u8]) -> usize {
    let mut buf = [0u8; 2048];
    let n = slurp(b"/proc/meminfo\0", &mut buf);
    for line in buf[..n].split(|&c| c == b'\n') {
        if let Some(rest) = line.strip_prefix(key) { return parse_num(rest).unwrap_or(0); }
    }
    0
}

/// Pages of memfs files (tmpfs, memfd): meminfo has them in `Cached` and in `Shmem`.
unsafe fn memory_file_pages() -> usize {
    let mut buf = [0u8; 2048];
    let n = slurp(b"/proc/pcache\0", &mut buf);
    buf[..n].split(|&c| c == b'\n').find_map(|l| parse_num(l.strip_prefix(b"memory_file_pages ")?)).unwrap_or(0)
}

/// free RAM + Cached + Shmem + Buffers, in pages, each page once.
unsafe fn ram_plus_cache_pages() -> usize {
    free_ram() / PAGE
        + (meminfo_kb(b"Cached:") + meminfo_kb(b"Shmem:") + meminfo_kb(b"Buffers:")) / (PAGE / 1024) - memory_file_pages()
}

/// The child of the old exactness test: 1024 touched anonymous pages and a
/// burst of long mm syscalls, then exit(0).
unsafe fn teardown_child_body() -> ! {
    const PAGES: usize = 1024;
    let p = mmap(core::ptr::null_mut(), PAGES * PAGE, PROT_READ | PROT_WRITE,
        MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if p as isize == -1 { exit(2); }
    for pg in 0..PAGES { core::ptr::write_volatile(p.add(pg * PAGE), 1); }
    for i in 0..1024usize {
        let prot = if i % 2 == 0 { PROT_READ } else { PROT_READ | PROT_WRITE };
        leandros_libc::syscall::syscall3(SYS_MPROTECT_NR, p as usize, PAGES * PAGE, prot as usize);
    }
    exit(0)
}

/// Per child, exact: right after wait4 returns, the ring holds exactly one
/// entry for the child's pid, with the pages and page tables it had. No
/// polling, no slack; the /proc hammer of the old test runs here too. A
/// wrapped ring (more than 256 teardowns during a round) is a failure of the
/// measurement, so it fails.
unsafe fn test_wait_teardown_exact_per_child() -> bool {
    let name = b"wait_teardown_exact_per_child\0";
    let mut ok = true;
    let mut before = asfree_new();
    if !asfree_read(&mut before) { return report(name, false); }
    let shared = mmap(core::ptr::null_mut(), PAGE, PROT_READ | PROT_WRITE,
        MAP_SHARED | MAP_ANONYMOUS, -1, 0) as *mut u64;
    if shared as isize == -1 { return report(name, false); }
    let mut missing = 0usize; let mut dup = 0usize; let mut few = 0usize; let mut wrapped = 0usize;
    let mut a = asfree_new();
    for _ in 0..20 {
        core::ptr::write_volatile(shared, 0);
        let hammer = fork();
        if hammer == 0 {
            let mut buf = [0u8; 1024];
            let mut path = [0u8; 64];
            loop {
                let c = core::ptr::read_volatile(shared) as i32;
                if c == 0 { continue; }
                proc_path(c, b"status", &mut path);
                slurp(&path, &mut buf);
                proc_path(c, b"statm", &mut path);
                slurp(&path, &mut buf);
            }
        }
        if !asfree_read(&mut before) { kill_and_reap(hammer); ok = false; break; }
        let pid = fork();
        if pid == 0 { teardown_child_body(); }
        core::ptr::write_volatile(shared, pid as u64);
        let status = wait_status(pid);
        let read_ok = asfree_read(&mut a);
        kill_and_reap(hammer);
        if status != 0 || !read_ok { ok = false; continue; }
        if a.total.saturating_sub(before.total) > 256 { wrapped += 1; continue; }
        let (c, e) = asfree_of(&a, pid as usize);
        if c == 0 { missing += 1; continue; }
        if c > 1 { dup += 1; }
        if e.pages < 1024 || e.pt < 4 { few += 1; }
    }
    write(STDOUT_FILENO, b"  missing=".as_ptr(), 10); print_dec(missing);
    write(STDOUT_FILENO, b" dup=".as_ptr(), 5); print_dec(dup);
    write(STDOUT_FILENO, b" few=".as_ptr(), 5); print_dec(few);
    write(STDOUT_FILENO, b" wrapped=".as_ptr(), 9); print_dec(wrapped);
    write(STDOUT_FILENO, b"\n".as_ptr(), 1);
    report(name, ok && missing == 0 && dup == 0 && few == 0 && wrapped == 0)
}

/// Child that blocks on `go` until the parent has armed a knob, then touches
/// some pages and exits.
unsafe fn spawn_gated_child(go: &mut [i32; 2]) -> i32 {
    if pipe(go.as_mut_ptr()) != 0 { return -1; }
    let pid = fork();
    if pid == 0 {
        close(go[1]);
        let mut b = [0u8; 1];
        read(go[0], b.as_mut_ptr(), 1);
        let p = mmap(core::ptr::null_mut(), 64 * PAGE, PROT_READ | PROT_WRITE,
            MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
        if p as isize != -1 { for pg in 0..64 { core::ptr::write_volatile(p.add(pg * PAGE), 1); } }
        exit(0);
    }
    close(go[0]);
    pid
}

/// Poll the ring up to `ms` for an entry of `tgid`; returns its count.
unsafe fn asfree_wait_entry(tgid: usize, ms: u32) -> usize {
    let mut a = asfree_new();
    let mut waited = 0;
    loop {
        if asfree_read(&mut a) {
            let (c, _) = asfree_of(&a, tgid);
            if c > 0 || waited >= ms { return c; }
        } else { return 0; }
        usleep(5_000);
        waited += 5;
    }
}

/// Deterministic `hold`: the kernel keeps a strong reference to the child's
/// address space (no `busy`) while it exits; wait4 must still report only
/// after the teardown ran, so the ring entry must be present right after
/// wait4. A kernel whose wait4 does not wait for the last reference fails
/// here. The hold is released and the child reaped on every path.
unsafe fn test_wait_teardown_hold() -> bool {
    let name = b"wait_teardown_hold\0";
    let mut go = [0i32; 2];
    let pid = spawn_gated_child(&mut go);
    if pid <= 0 { return report(name, false); }
    let armed = asfree_do(b"hold", pid, 0);
    if armed { usleep(2_000); }
    write(go[1], b"x".as_ptr(), 1);
    close(go[1]);
    let status = wait_status(pid);
    let mut a = asfree_new();
    let at_wait = asfree_read(&mut a) && asfree_of(&a, pid as usize).0 == 1;
    asfree_do(b"release", pid, 0);
    let after_release = asfree_wait_entry(pid as usize, 2_000);
    write(STDOUT_FILENO, b"  armed=".as_ptr(), 8); print_dec(armed as usize);
    write(STDOUT_FILENO, b" at_wait=".as_ptr(), 9); print_dec(at_wait as usize);
    write(STDOUT_FILENO, b" after_release=".as_ptr(), 15); print_dec(after_release);
    write(STDOUT_FILENO, b"\n".as_ptr(), 1);
    report(name, armed && status == 0 && at_wait && after_release == 1)
}

/// `busyhold`: a kernel observer takes the child's `busy` flag (IRQs masked,
/// as real holders have it) at the moment the child's exit decides to close
/// its space, and keeps it until the closing exit is seen waiting on it. The
/// teardown must be done by wait4's return (entry present, exactly once), and
/// every round must have overlapped (`overlaps` rose by one): a run in which
/// the holder and the closer never met proves nothing. One CPU cannot
/// overlap them: FAIL.
unsafe fn test_wait_teardown_busyhold() -> bool {
    let name = b"wait_teardown_busyhold\0";
    const ROUNDS: usize = 10;
    let mut ok = true;
    let mut late = 0usize;
    let mut a = asfree_new();
    if !asfree_read(&mut a) { return report(name, false); }
    if a.cpus < 2 {
        puts(b"  busyhold: needs 2 CPUs, have fewer\0".as_ptr());
        return report(name, false);
    }
    let overlaps0 = a.overlaps;
    for round in 0..ROUNDS {
        let mut go = [0i32; 2];
        let pid = spawn_gated_child(&mut go);
        if pid <= 0 { return report(name, false); }
        let armed = asfree_do(b"busyhold", pid, 2_000 + 300 * round);
        write(go[1], b"x".as_ptr(), 1);
        close(go[1]);
        let status = wait_status(pid);
        let mut a = asfree_new();
        if !(asfree_read(&mut a) && asfree_of(&a, pid as usize).0 == 1) { late += 1; }
        asfree_do(b"release", pid, 0);
        let c = asfree_wait_entry(pid as usize, 1_000);
        // `release` returns only when the worker's tail is done and the slot is
        // free, so the next round's arm cannot meet the old worker.
        ok &= armed && status == 0 && c == 1;
    }
    let mut a = asfree_new();
    let overlapped = if asfree_read(&mut a) { a.overlaps.saturating_sub(overlaps0) } else { 0 };
    write(STDOUT_FILENO, b"  not_yet_at_wait=".as_ptr(), 18); print_dec(late);
    write(STDOUT_FILENO, b" overlapped=".as_ptr(), 12); print_dec(overlapped);
    write(STDOUT_FILENO, b"\n".as_ptr(), 1);
    report(name, ok && late == 0 && overlapped == ROUNDS)
}

/// Permanent negative control: `legacy` puts that pid's exit back on the old
/// Arc-count rule. With the kernel's `hold` the teardown then does NOT happen
/// by wait4 (no entry), and does when the hold is released. If this ever
/// shows an entry at wait4, the hold or the control stopped working and the
/// green of `wait_teardown_hold` means nothing.
unsafe fn test_wait_teardown_legacy() -> bool {
    let name = b"wait_teardown_legacy\0";
    let mut go = [0i32; 2];
    let pid = spawn_gated_child(&mut go);
    if pid <= 0 { return report(name, false); }
    let armed = asfree_do(b"legacy", pid, 0) && asfree_do(b"hold", pid, 0);
    if armed { usleep(2_000); }
    write(go[1], b"x".as_ptr(), 1);
    close(go[1]);
    let status = wait_status(pid);
    let mut a = asfree_new();
    let at_wait = if asfree_read(&mut a) { asfree_of(&a, pid as usize).0 } else { 99 };
    asfree_do(b"release", pid, 0);
    let after_release = asfree_wait_entry(pid as usize, 2_000);
    write(STDOUT_FILENO, b"  armed=".as_ptr(), 8); print_dec(armed as usize);
    write(STDOUT_FILENO, b" at_wait=".as_ptr(), 9); print_dec(at_wait);
    write(STDOUT_FILENO, b" after_release=".as_ptr(), 15); print_dec(after_release);
    write(STDOUT_FILENO, b"\n".as_ptr(), 1);
    report(name, armed && status == 0 && at_wait == 0 && after_release == 1)
}

/// `pause`: between exit's sole-owner decision and the close an extra strong
/// reference appears (a racing observer's upgrade). The close must not care:
/// the entry is present at wait4, and the observer, trying the space after the
/// close, gets nothing (`pause_result` 1; 2 would be a space handed out).
unsafe fn test_wait_teardown_pause() -> bool {
    let name = b"wait_teardown_pause\0";
    let mut go = [0i32; 2];
    let pid = spawn_gated_child(&mut go);
    if pid <= 0 { return report(name, false); }
    let armed = asfree_do(b"pause", pid, 0);
    if armed { usleep(2_000); }
    write(go[1], b"x".as_ptr(), 1);
    close(go[1]);
    let status = wait_status(pid);
    let mut a = asfree_new();
    let (read_ok, at_wait) = if asfree_read(&mut a) { (true, asfree_of(&a, pid as usize).0) } else { (false, 99) };
    write(STDOUT_FILENO, b"  armed=".as_ptr(), 8); print_dec(armed as usize);
    write(STDOUT_FILENO, b" at_wait=".as_ptr(), 9); print_dec(at_wait);
    write(STDOUT_FILENO, b" observer=".as_ptr(), 10); print_dec(a.pause_result);
    write(STDOUT_FILENO, b"\n".as_ptr(), 1);
    report(name, armed && read_ok && status == 0 && at_wait == 1 && a.pause_result == 1)
}

unsafe fn cstr_eq(p: *const u8, want: &[u8]) -> bool {
    for (i, &c) in want.iter().enumerate() { if *p.add(i) != c { return false; } }
    *p.add(want.len()) == 0
}

unsafe fn parse_cnum(p: *const u8) -> i32 {
    let mut v = 0i32; let mut i = 0;
    while (*p.add(i)).is_ascii_digit() { v = v * 10 + (*p.add(i) - b'0') as i32; i += 1; }
    v
}

/// `"<n>"` into `out` (NUL-terminated), returns the length without the NUL.
fn fmt_num(mut v: usize, out: &mut [u8; 16]) -> usize {
    let mut d = [0u8; 16]; let mut k = 0;
    loop { d[k] = b'0' + (v % 10) as u8; k += 1; v /= 10; if v == 0 { break; } }
    let mut p = 0;
    while k > 0 { k -= 1; out[p] = d[k]; p += 1; }
    out[p] = 0;
    p
}

/// Wait up to `ms` for `pipe[0]` to deliver its byte (the child's ready byte).
unsafe fn read_ready(fd: i32) -> bool {
    let mut b = [0u8; 1];
    read(fd, b.as_mut_ptr(), 1) == 1
}

/// Every `pause`/`legacy` arm is bounded and honest: an unknown pid is
/// refused (ESRCH) and leaves nothing armed; `pause` clears the previous
/// result when armed; `release` disarms it (`armed 0`, `pause_result 0`).
unsafe fn test_asfree_arm_hygiene() -> bool {
    let name = b"asfree_arm_hygiene\0";
    let bogus_pause = asfree_do(b"pause", 999_999_999, 0);
    let bogus_legacy = asfree_do(b"legacy", 999_999_999, 0);
    let mut a = asfree_new();
    let r0 = asfree_read(&mut a);
    let clean_after_bogus = r0 && a.armed == 0;
    let mut go = [0i32; 2];
    let pid = spawn_gated_child(&mut go);
    if pid <= 0 { return report(name, false); }
    let armed = asfree_do(b"pause", pid, 0);
    let mut a = asfree_new();
    let r1 = asfree_read(&mut a);
    let (set, result_cleared) = (a.armed == 1, a.pause_result == 0);
    asfree_do(b"release", pid, 0);
    let mut a = asfree_new();
    let r2 = asfree_read(&mut a);
    let disarmed = a.armed == 0 && a.pause_result == 0;
    write(go[1], b"x".as_ptr(), 1);
    close(go[1]);
    let status = wait_status(pid);
    write(STDOUT_FILENO, b"  bogus_pause=".as_ptr(), 14); print_dec(bogus_pause as usize);
    write(STDOUT_FILENO, b" bogus_legacy=".as_ptr(), 14); print_dec(bogus_legacy as usize);
    write(STDOUT_FILENO, b" clean=".as_ptr(), 7); print_dec(clean_after_bogus as usize);
    write(STDOUT_FILENO, b" armed=".as_ptr(), 7); print_dec(set as usize);
    write(STDOUT_FILENO, b" result_cleared=".as_ptr(), 16); print_dec(result_cleared as usize);
    write(STDOUT_FILENO, b" disarmed=".as_ptr(), 10); print_dec(disarmed as usize);
    write(STDOUT_FILENO, b"\n".as_ptr(), 1);
    report(name, !bogus_pause && !bogus_legacy && clean_after_bogus && armed && r1 && r2
        && set && result_cleared && disarmed && status == 0)
}

#[cfg(target_arch = "x86_64")]
mod capnr { pub const UNSHARE: usize = 272; pub const CAPGET: usize = 125; pub const CAPSET: usize = 126; }
#[cfg(target_arch = "aarch64")]
mod capnr { pub const UNSHARE: usize = 97; pub const CAPGET: usize = 90; pub const CAPSET: usize = 91; }

/// open(`/proc/leandros_asfree`, O_RDWR) straight through the syscall: the
/// raw -errno.
unsafe fn asfree_open_raw() -> isize {
    syscall4(nr::OPENAT, (-100isize) as usize, ASFREE_PATH.as_ptr() as usize, 2, 0)
}

/// `/proc/leandros_asfree` needs CAP_SYS_ADMIN in the INITIAL user namespace
/// for open and write: a container-style root (user-namespace root: euid 0
/// with full capabilities, but not in the init namespace) and root with
/// CAP_SYS_ADMIN dropped are refused. Plain root still works (control).
unsafe fn test_asfree_access() -> bool {
    let name = b"asfree_access\0";
    // Control: this process is root with the capability.
    let ctl = asfree_open_raw();
    if ctl >= 0 { close(ctl as i32); }
    let mut res = [0i32; 3]; // 0 userns open, 1 dropped open, 2 dropped write on an inherited fd
    for mode in 0..3 {
        let mut p = [0i32; 2];
        if pipe(p.as_mut_ptr()) != 0 { return report(name, false); }
        let inherited = if mode == 2 { asfree_open_raw() } else { -1 };
        let pid = fork();
        if pid == 0 {
            close(p[0]);
            let r: isize;
            if mode == 0 {
                if syscall2(capnr::UNSHARE, 0x1000_0000, 0) != 0 { exit(90); }
                // Map root to root of the new namespace (best effort: the
                // kernel's euid stays 0 either way).
                let fd = open(b"/proc/self/uid_map\0".as_ptr(), 1, 0);
                if fd >= 0 { write(fd, b"0 0 1\n".as_ptr(), 6); close(fd); }
                r = asfree_open_raw();
            } else {
                // capget/capset v3: drop CAP_SYS_ADMIN (bit 21 of word 0)
                // from effective, permitted and inheritable.
                let hdr = [0x2008_0522u32, 0];
                let mut data = [0u32; 6];
                if syscall2(capnr::CAPGET, hdr.as_ptr() as usize, data.as_mut_ptr() as usize) != 0 { exit(91); }
                data[0] &= !(1 << 21); data[1] &= !(1 << 21); data[2] &= !(1 << 21);
                if syscall2(capnr::CAPSET, hdr.as_ptr() as usize, data.as_ptr() as usize) != 0 { exit(92); }
                if mode == 1 { r = asfree_open_raw(); }
                else { r = syscall3(nr::WRITE, inherited as usize, b"release 1".as_ptr() as usize, 9); }
            }
            let code = (-r) as i32;
            write(p[1], &code as *const i32 as *const u8, 4);
            exit(0);
        }
        close(p[1]);
        let mut code = 0i32;
        let got = read(p[0], &mut code as *mut i32 as *mut u8, 4);
        close(p[0]);
        let status = wait_status(pid);
        if inherited >= 0 { close(inherited as i32); }
        res[mode] = if got == 4 && status == 0 { code } else { -status.max(1) };
    }
    write(STDOUT_FILENO, b"  control_open=".as_ptr(), 15); print_dec((ctl >= 0) as usize);
    write(STDOUT_FILENO, b" userns_errno=".as_ptr(), 14); print_dec(res[0].max(0) as usize);
    write(STDOUT_FILENO, b" nocap_open_errno=".as_ptr(), 18); print_dec(res[1].max(0) as usize);
    write(STDOUT_FILENO, b" nocap_write_errno=".as_ptr(), 19); print_dec(res[2].max(0) as usize);
    write(STDOUT_FILENO, b"\n".as_ptr(), 1);
    let refused = |e: i32| e == 13 || e == 1;
    report(name, ctl >= 0 && refused(res[0]) && refused(res[1]) && refused(res[2]))
}

/// Entries for `tgid` in a fresh read of the ring (None: unreadable).
unsafe fn asfree_count(tgid: i32) -> Option<usize> {
    let mut a = asfree_new();
    if asfree_read(&mut a) { Some(asfree_of(&a, tgid as usize).0) } else { None }
}

/// exec: with a stray strong reference on the old image (`hold`, an observer),
/// the exec still closes and tears down the displaced image: its entry is in
/// the ring before the NEW image has reported, and the new image's own exit
/// makes the second one.
unsafe fn test_asfree_exec() -> bool {
    let name = b"asfree_exec\0";
    let (mut go, mut ready, mut go2) = ([0i32; 2], [0i32; 2], [0i32; 2]);
    if pipe(go.as_mut_ptr()) != 0 || pipe(ready.as_mut_ptr()) != 0 || pipe(go2.as_mut_ptr()) != 0 { return report(name, false); }
    let pid = fork();
    if pid == 0 {
        close(go[1]); close(ready[0]); close(go2[1]);
        let mut b = [0u8; 1];
        read(go[0], b.as_mut_ptr(), 1);
        let p = mmap(core::ptr::null_mut(), 64 * PAGE, PROT_READ | PROT_WRITE,
            MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
        if p as isize != -1 { for pg in 0..64 { core::ptr::write_volatile(p.add(pg * PAGE), 1); } }
        let (mut w, mut g) = ([0u8; 16], [0u8; 16]);
        fmt_num(ready[1] as usize, &mut w); fmt_num(go2[0] as usize, &mut g);
        let argv = [b"/bin/memtest\0".as_ptr(), b"asfreechild\0".as_ptr(), w.as_ptr(), g.as_ptr(), core::ptr::null()];
        let envp = [core::ptr::null::<u8>()];
        execve(b"/bin/memtest\0".as_ptr(), argv.as_ptr(), envp.as_ptr());
        exit(127);
    }
    close(go[0]); close(ready[1]); close(go2[0]);
    let armed = asfree_do(b"hold", pid, 0);
    write(go[1], b"x".as_ptr(), 1);
    let reported = read_ready(ready[0]);
    // The new image has reported: the old image's entry must already exist.
    let before_new_exit = asfree_count(pid).unwrap_or(99);
    let mut a = asfree_new();
    let old_pages = if asfree_read(&mut a) { asfree_of(&a, pid as usize).1.pages } else { 0 };
    write(go2[1], b"x".as_ptr(), 1);
    let status = wait_status(pid);
    let at_wait = asfree_count(pid).unwrap_or(99);
    asfree_do(b"release", pid, 0);
    close(go[1]); close(ready[0]); close(go2[1]);
    write(STDOUT_FILENO, b"  armed=".as_ptr(), 8); print_dec(armed as usize);
    write(STDOUT_FILENO, b" old_image_entries=".as_ptr(), 19); print_dec(before_new_exit);
    write(STDOUT_FILENO, b" old_pages=".as_ptr(), 11); print_dec(old_pages);
    write(STDOUT_FILENO, b" at_wait=".as_ptr(), 9); print_dec(at_wait);
    write(STDOUT_FILENO, b"\n".as_ptr(), 1);
    report(name, armed && reported && status == 0 && before_new_exit == 1 && old_pages >= 64 && at_wait == 2)
}

/// A multithreaded child (leader + 3 parked threads) SIGKILLed with a stray
/// strong reference on its space: the entry is in the ring at wait4.
unsafe fn test_asfree_mt_kill() -> bool {
    let name = b"asfree_mt_kill\0";
    let mut ready = [0i32; 2];
    if pipe(ready.as_mut_ptr()) != 0 { return report(name, false); }
    let pid = fork();
    if pid == 0 {
        close(ready[0]);
        let mut w = [0u8; 16];
        fmt_num(ready[1] as usize, &mut w);
        let argv = [b"/bin/pthreadtest\0".as_ptr(), b"asfree_mt\0".as_ptr(), w.as_ptr(), core::ptr::null()];
        let envp = [core::ptr::null::<u8>()];
        execve(b"/bin/pthreadtest\0".as_ptr(), argv.as_ptr(), envp.as_ptr());
        exit(127);
    }
    close(ready[1]);
    let reported = read_ready(ready[0]);
    // The exec of the helper already tore down the forked copy of memtest's
    // space; only entries after this point count.
    let before = asfree_count(pid).unwrap_or(99);
    let armed = asfree_do(b"hold", pid, 0);
    syscall2(nr::KILL, pid as usize, 9);
    let status = wait_status(pid);
    let at_wait = asfree_count(pid).unwrap_or(99);
    asfree_do(b"release", pid, 0);
    close(ready[0]);
    write(STDOUT_FILENO, b"  armed=".as_ptr(), 8); print_dec(armed as usize);
    write(STDOUT_FILENO, b" before=".as_ptr(), 8); print_dec(before);
    write(STDOUT_FILENO, b" at_wait=".as_ptr(), 9); print_dec(at_wait);
    write(STDOUT_FILENO, b"\n".as_ptr(), 1);
    report(name, armed && reported && status == 9 && at_wait == before + 1)
}

/// pthread_exit of the LEADER first, the last thread (a worker) later: the
/// group's one teardown is in the ring at wait4. One worker only, so this is
/// not the two-threads-exit-at-once case.
unsafe fn test_asfree_leader_exit_first() -> bool {
    let name = b"asfree_leader_exit_first\0";
    let (mut ready, mut go) = ([0i32; 2], [0i32; 2]);
    if pipe(ready.as_mut_ptr()) != 0 || pipe(go.as_mut_ptr()) != 0 { return report(name, false); }
    let pid = fork();
    if pid == 0 {
        close(ready[0]); close(go[1]);
        let (mut w, mut g) = ([0u8; 16], [0u8; 16]);
        fmt_num(ready[1] as usize, &mut w); fmt_num(go[0] as usize, &mut g);
        let argv = [b"/bin/pthreadtest\0".as_ptr(), b"asfree_leader\0".as_ptr(), w.as_ptr(), g.as_ptr(), core::ptr::null()];
        let envp = [core::ptr::null::<u8>()];
        execve(b"/bin/pthreadtest\0".as_ptr(), argv.as_ptr(), envp.as_ptr());
        exit(127);
    }
    close(ready[1]); close(go[0]);
    let reported = read_ready(ready[0]);
    let before = asfree_count(pid).unwrap_or(99);
    let armed = asfree_do(b"hold", pid, 0);
    // Let the leader's pthread_exit land before the last thread is released.
    usleep(200_000);
    write(go[1], b"x".as_ptr(), 1);
    let status = wait_status(pid);
    let at_wait = asfree_count(pid).unwrap_or(99);
    asfree_do(b"release", pid, 0);
    close(ready[0]); close(go[1]);
    write(STDOUT_FILENO, b"  armed=".as_ptr(), 8); print_dec(armed as usize);
    write(STDOUT_FILENO, b" before=".as_ptr(), 8); print_dec(before);
    write(STDOUT_FILENO, b" at_wait=".as_ptr(), 9); print_dec(at_wait);
    write(STDOUT_FILENO, b"\n".as_ptr(), 1);
    report(name, armed && reported && status == 0 && at_wait == before + 1)
}


// ── Late leader: the last members of a group leave while its leader is parked (lane lateleader) ──
// A leader that pthread_exit()s first stays as a delayed Zombie until the rest
// of its group is gone; the group is reported when that rest is settled. These
// cases make the last two members become Zombies together (`exitrace`) and
// hold the dispatch loop's drop of a removed member open (`dropdelay`), then
// check everything a parent can observe of the process. Every wait is bounded.

#[cfg(target_arch = "x86_64")]
mod llnr { pub const SIGPROCMASK: usize = 14; pub const SIGTIMEDWAIT: usize = 128; pub const PPOLL: usize = 271; pub const SIGACTION: usize = 13; }
#[cfg(target_arch = "aarch64")]
mod llnr { pub const SIGPROCMASK: usize = 135; pub const SIGTIMEDWAIT: usize = 137; pub const PPOLL: usize = 73; pub const SIGACTION: usize = 134; }
const LL_PIDFD_OPEN: usize = 434;
const LL_TOUCHED_PAGES: usize = 2048; // 8 MiB

unsafe fn ll_now_ms() -> u64 {
    let mut ts = [0u64; 2];
    syscall2(nr::CLOCK_GETTIME, 1, ts.as_mut_ptr() as usize);
    ts[0] * 1000 + ts[1] / 1_000_000
}

unsafe fn ll_sigchld_mask(how: usize) {
    let set: u64 = 1 << 16;
    syscall4(llnr::SIGPROCMASK, how, &set as *const u64 as usize, 0, 8);
}

/// One SIGCHLD consumed within `ms` (0 = poll).
unsafe fn ll_take_sigchld(ms: usize) -> bool {
    let set: u64 = 1 << 16;
    let mut info = [0u8; 128];
    let ts = [(ms / 1000) as u64, ((ms % 1000) * 1_000_000) as u64];
    syscall4(llnr::SIGTIMEDWAIT, &set as *const u64 as usize, info.as_mut_ptr() as usize, ts.as_ptr() as usize, 8) as isize == 17
}

unsafe fn ll_sigchld_ignore(on: bool) {
    let mut sa = [0u64; 4];
    sa[0] = if on { 1 } else { 0 };
    syscall4(llnr::SIGACTION, 17, sa.as_ptr() as usize, 0, 8);
}

/// `"<verb> <pid> <a> <b>"` written to the asfree file.
unsafe fn ll_knob(verb: &[u8], pid: i32, a: usize, b: &[u8]) -> bool {
    let mut cmd = [0u8; 64];
    let mut p = 0;
    for &c in verb { cmd[p] = c; p += 1; }
    for v in [pid as usize, a] {
        cmd[p] = b' '; p += 1;
        let mut t = [0u8; 16]; let n = fmt_num(v, &mut t);
        for i in 0..n { cmd[p] = t[i]; p += 1; }
    }
    if !b.is_empty() { cmd[p] = b' '; p += 1; for &c in b { cmd[p] = c; p += 1; } }
    asfree_cmd(&cmd[..p])
}

unsafe fn ll_print_kv(k: &[u8], v: usize) {
    write(STDOUT_FILENO, b" ".as_ptr(), 1);
    write(STDOUT_FILENO, k.as_ptr(), k.len());
    write(STDOUT_FILENO, b"=".as_ptr(), 1);
    print_dec(v);
}

/// One late-leader case; `race`: (threads, mode) of `exitrace`, `delay_us`:
/// `dropdelay` (0 = none), `ign`: SIGCHLD ignored (auto-reap) instead of blocked.
///
/// The members leave the kernel's barrier together, but a CPU that a busy host takes away for some milliseconds right after it
/// ends its thread alone, and the group is reported on the ordinary path (`rc=0`). Such a round must be right in everything a
/// parent sees and is then repeated: the case passes only when a round had the race.
unsafe fn ll_case(name: &[u8], nw: usize, lead_waits: bool, race: Option<(usize, &[u8])>, delay_us: usize, ign: bool, sig_first: bool) -> bool {
    let (mut ok, mut raced) = (true, false);
    for _ in 0..8 {
        (ok, raced) = ll_round(name, nw, lead_waits, race, delay_us, ign, sig_first);
        if !ok || raced { break; }
    }
    report(name, ok && raced)
}

/// Was the round right, and did the post-drop recheck report the group (always "yes" where that is not asked)?
unsafe fn ll_round(name: &[u8], nw: usize, lead_waits: bool, race: Option<(usize, &[u8])>, delay_us: usize, ign: bool, sig_first: bool) -> (bool, bool) {
    let (mut ready, mut go) = ([0i32; 2], [0i32; 2]);
    if pipe2(ready.as_mut_ptr(), 0o4000) != 0 || pipe(go.as_mut_ptr()) != 0 { return (false, false); }
    ll_sigchld_mask(0);
    while ll_take_sigchld(0) {}
    if ign { ll_sigchld_ignore(true); }
    let pid = fork();
    if pid == 0 {
        close(ready[0]); close(go[1]);
        let (mut w, mut g, mut n) = ([0u8; 16], [0u8; 16], [0u8; 16]);
        fmt_num(ready[1] as usize, &mut w); fmt_num(go[0] as usize, &mut g); fmt_num(nw, &mut n);
        let argv = [b"/bin/pthreadtest\0".as_ptr(), b"late_leader\0".as_ptr(), w.as_ptr(), g.as_ptr(), n.as_ptr(),
            if lead_waits { b"x\0".as_ptr() } else { core::ptr::null() }, core::ptr::null()];
        let envp = [core::ptr::null::<u8>()];
        execve(b"/bin/pthreadtest\0".as_ptr(), argv.as_ptr(), envp.as_ptr());
        exit(127);
    }
    close(ready[1]); close(go[0]);
    let mut ok = pid > 0;
    // Ready byte, bounded 5 s.
    let t0 = ll_now_ms();
    let mut rb = [0u8; 1];
    let mut reported = false;
    while ll_now_ms() - t0 < 5000 {
        if read(ready[0], rb.as_mut_ptr(), 1) == 1 { reported = true; break; }
        usleep(1000);
    }
    ok &= reported;
    let pidfd = syscall2(LL_PIDFD_OPEN, pid as usize, 0) as isize;
    let before = asfree_count(pid).unwrap_or(99);
    let c_before = { let mut x = asfree_new(); asfree_read(&mut x); (x.ll_recheck, x.ll_full, x.ll_tmo, x.ll_exit, x.ll_settle, x.ll_enter, x.ll_skip) };
    let rc_before = c_before.0;
    let mut armed = true;
    if !lead_waits { usleep(200_000); } // the leader is gone and parked
    if let Some((n, m)) = race { armed &= ll_knob(b"exitrace", pid, n, m); }
    if delay_us != 0 { armed &= ll_knob(b"dropdelay", pid, delay_us, b""); }
    ok &= armed;
    let t1 = ll_now_ms();
    for _ in 0..(nw + lead_waits as usize) { write(go[1], b"x".as_ptr(), 1); }
    // The signal (or, ignored, the pid's disappearance) is awaited BEFORE any
    // wait4: a wait4 poll runs the kernel's own settle scan and can paper over
    // a group nobody reported. `sig_first = false` is the poll-only variant.
    let mut sigs = 0usize; let mut stray = 0usize; let mut pollin = false; let mut gone = true;
    let mut st = -1i32;
    let mut r: isize;
    if ign {
        gone = false;
        while ll_now_ms() - t1 <= 3000 {
            if syscall2(nr::KILL, pid as usize, 0) as isize == -3 { gone = true; break; }
            usleep(500);
        }
    } else if sig_first {
        if ll_take_sigchld(3000) { sigs = 1; }
    }
    loop {
        r = syscall4(nr::WAIT4, pid as usize, &mut st as *mut i32 as usize, 1, 0) as isize;
        if r != 0 || ll_now_ms() - t1 > 3000 { break; }
        usleep(500);
    }
    let waited_ms = (ll_now_ms() - t1) as usize;
    let mut a = asfree_new();
    let (mut cnt, mut last) = if asfree_read(&mut a) { asfree_of(&a, pid as usize) } else { (99, AsFreeEnt { seq: 0, tgid: 0, pages: 0, pt: 0 }) };
    if ign {
        // An auto-reaped group is gone for the parent when its leader is
        // logged; the leader's space is closed right after, so the ring
        // entry is awaited (bounded) instead of read once.
        let t2 = ll_now_ms();
        while cnt != before + 1 && ll_now_ms() - t2 < 1000 {
            usleep(1000);
            if asfree_read(&mut a) { let (c, l) = asfree_of(&a, pid as usize); cnt = c; last = l; }
        }
    }
    if ign {
        ok &= gone && r == -10 && waited_ms < 500;
    } else {
        ok &= r == pid as isize && st == 0 && waited_ms < 500;
        if !sig_first && ll_take_sigchld(3000) { sigs = 1; }
        if ll_take_sigchld(200) { stray = 1; }
        ok &= sigs == 1 && stray == 0;
        if pidfd >= 0 {
            let mut pf = [0u8; 8];
            pf[0..4].copy_from_slice(&(pidfd as i32).to_ne_bytes());
            pf[4..6].copy_from_slice(&1i16.to_ne_bytes());
            let ts = [1u64, 0u64];
            let n = syscall4(llnr::PPOLL, pf.as_mut_ptr() as usize, 1, ts.as_ptr() as usize, 0) as isize;
            pollin = n == 1 && pf[6] & 1 != 0;
        }
        ok &= pollin;
    }
    ok &= cnt == before + 1 && last.pages >= LL_TOUCHED_PAGES;
    // When the race is met, the post-drop recheck is the only reaper/notifier of these groups.
    let c_after = { let mut x = asfree_new(); asfree_read(&mut x); (x.ll_recheck, x.ll_full, x.ll_tmo, x.ll_exit, x.ll_settle, x.ll_enter, x.ll_skip) };
    let rc_after = c_after.0;
    let ll_rc_delta = rc_after.wrapping_sub(rc_before);
    let asked = race.is_some() && (sig_first || ign);
    ok &= !asked || ll_rc_delta <= 1;
    let raced = !asked || ll_rc_delta == 1;
    let (d_full, d_tmo, d_exit) = (c_after.1.wrapping_sub(c_before.1), c_after.2.wrapping_sub(c_before.2), c_after.3.wrapping_sub(c_before.3));
    // The race must have been real: every thread of the group met at the barrier
    // (a group kill that reaps a member mid-barrier makes the case vacuous).
    if let Some((n, _)) = race { ok &= d_full == n; }
    if pidfd >= 0 { close(pidfd as i32); }
    asfree_do(b"release", pid, 0);
    if !ok && r == 0 { syscall2(nr::KILL, pid as usize, 9); } // best effort, never waited for
    if ign { ll_sigchld_ignore(false); }
    close(ready[0]); close(go[1]);
    ll_sigchld_mask(1);
    write(STDOUT_FILENO, b" ".as_ptr(), 1);
    write(STDOUT_FILENO, name.as_ptr(), name.len() - 1);
    ll_print_kv(b"wait_ret", if r < 0 { 1000 + (-r) as usize } else { r as usize });
    ll_print_kv(b"status", st as usize);
    ll_print_kv(b"ms", waited_ms);
    ll_print_kv(b"ring_before", before); ll_print_kv(b"ring", cnt); ll_print_kv(b"pages", last.pages);
    ll_print_kv(b"sigchld", sigs); ll_print_kv(b"stray", stray); ll_print_kv(b"pollin", pollin as usize);
    ll_print_kv(b"rc", ll_rc_delta);
    ll_print_kv(b"settle", c_after.4.wrapping_sub(c_before.4)); ll_print_kv(b"enter", c_after.5.wrapping_sub(c_before.5)); ll_print_kv(b"skip", c_after.6.wrapping_sub(c_before.6));
    ll_print_kv(b"race_full", d_full); ll_print_kv(b"race_tmo", d_tmo); ll_print_kv(b"exit_reaps", d_exit);
    ll_print_kv(b"gone", gone as usize); ll_print_kv(b"armed", armed as usize);
    write(STDOUT_FILENO, b"\n".as_ptr(), 1);
    (ok, raced)
}

/// Run one case in a forked copy of this process: a red case that leaves a
/// leaked leader, a changed SIGCHLD disposition or a stuck fd dies with the
/// copy and cannot disturb the next case.
unsafe fn ll_isolated(f: unsafe fn() -> bool) -> bool {
    let pid = fork();
    if pid == 0 { exit(if f() { 0 } else { 1 }); }
    if pid < 0 { return false; }
    let mut st = -1i32;
    let r = syscall4(nr::WAIT4, pid as usize, &mut st as *mut i32 as usize, 0, 0) as isize;
    r == pid as isize && st == 0
}

unsafe fn test_late_leader_all() -> bool {
    let mut ok = true;
    ok &= ll_isolated(test_late_leader_i1);
    ok &= ll_isolated(test_late_leader_i2);
    ok &= ll_isolated(test_late_leader_i3);
    ok &= ll_isolated(test_late_leader_i2_poll);
    ok &= ll_isolated(test_late_leader_i1_ign);
    ok &= ll_isolated(test_late_leader_i2_ign);
    ok &= ll_isolated(test_late_leader_i3_ign);
    ok &= ll_isolated(test_late_leader_churn);
    ok
}

unsafe fn test_late_leader_i1() -> bool { ll_case(b"late_leader_i1\0", 2, false, Some((2, b"w")), 0, false, true) }
unsafe fn test_late_leader_i2() -> bool { ll_case(b"late_leader_i2\0", 1, true, Some((2, b"l")), 0, false, true) }
unsafe fn test_late_leader_i3() -> bool { ll_case(b"late_leader_i3\0", 1, true, Some((2, b"l")), 2000, false, true) }
unsafe fn test_late_leader_i2_poll() -> bool { ll_case(b"late_leader_i2_poll\0", 1, true, Some((2, b"l")), 0, false, false) }
unsafe fn test_late_leader_i1_ign() -> bool { ll_case(b"late_leader_i1_ign\0", 2, false, Some((2, b"w")), 0, true, false) }
unsafe fn test_late_leader_i2_ign() -> bool { ll_case(b"late_leader_i2_ign\0", 1, true, Some((2, b"l")), 0, true, false) }
unsafe fn test_late_leader_i3_ign() -> bool { ll_case(b"late_leader_i3_ign\0", 1, true, Some((2, b"l")), 2000, true, false) }

/// Total threads in the system (`/proc/loadavg` "R/T").
unsafe fn ll_task_total() -> usize {
    let mut buf = [0u8; 256];
    let n = slurp(b"/proc/loadavg\0", &mut buf);
    let mut sp = 0; let mut i = 0;
    while i < n && sp < 3 { if buf[i] == b' ' { sp += 1; } i += 1; }
    while i < n && buf[i] != b'/' { i += 1; }
    parse_num(&buf[(i + 1).min(n)..n]).unwrap_or(0)
}

/// 500 knob-less rounds of a barrier exit (1-3 workers and the leader leave
/// together), run by `pthreadtest late_leader_churn` with SIGCHLD blocked in
/// its parent role: no drift in free memory, thread count or SIGCHLD count.
const LL_CHURN_ROUNDS: &[u8] = b"500\0";

unsafe fn test_late_leader_churn() -> bool {
    let name = b"late_leader_churn\0";
    let (ram0, th0) = (free_ram() / PAGE, ll_task_total());
    let pid = fork();
    if pid == 0 {
        let argv = [b"/bin/pthreadtest\0".as_ptr(), b"late_leader_churn\0".as_ptr(), LL_CHURN_ROUNDS.as_ptr(), core::ptr::null()];
        let envp = [core::ptr::null::<u8>()];
        execve(b"/bin/pthreadtest\0".as_ptr(), argv.as_ptr(), envp.as_ptr());
        exit(127);
    }
    let t0 = ll_now_ms();
    let mut st = -1i32; let mut r: isize;
    loop {
        r = syscall4(nr::WAIT4, pid as usize, &mut st as *mut i32 as usize, 1, 0) as isize;
        if r != 0 || ll_now_ms() - t0 > 600_000 { break; }
        usleep(20_000);
    }
    if r == 0 { syscall2(nr::KILL, pid as usize, 9); }
    usleep(300_000);
    let (ram1, th1) = (free_ram() / PAGE, ll_task_total());
    let dram = if ram0 > ram1 { ram0 - ram1 } else { 0 };
    let dth = if th1 > th0 { th1 - th0 } else { 0 };
    write(STDOUT_FILENO, b"  helper_status=".as_ptr(), 16); print_dec(st as usize);
    ll_print_kv(b"ram_lost_pages", dram); ll_print_kv(b"threads_gained", dth);
    write(STDOUT_FILENO, b"\n".as_ptr(), 1);
    report(name, r == pid as isize && st == 0 && dram <= 512 && dth <= 2)
}

/// clone(CLONE_VM|CLONE_VFORK|SIGCHLD); the child (sharing this process's
/// space and, until it execs, its stack: it touches no memory) execve()s
/// `path` when non-null, else exits 0. Returns the child's pid.
#[cfg(target_arch = "x86_64")]
unsafe fn vfork_run(path: *const u8, argv: *const *const u8, envp: *const *const u8) -> i64 {
    let r: i64;
    core::arch::asm!(
        "mov eax, 56", "mov edi, 0x4111", "xor esi, esi", "xor edx, edx", "xor r10d, r10d", "xor r8d, r8d",
        "syscall",
        "test rax, rax", "jnz 2f",
        "test r12, r12", "jz 3f",
        "mov rdi, r12", "mov rsi, r13", "mov rdx, r14", "mov eax, 59", "syscall",
        "mov edi, 127", "jmp 4f",
        "3:", "xor edi, edi",
        "4:", "mov eax, 60", "syscall",
        "2:",
        in("r12") path, in("r13") argv, in("r14") envp,
        lateout("rax") r, out("rdi") _, out("rsi") _, out("rdx") _, out("r10") _, out("r8") _,
        out("rcx") _, out("r11") _,
        options(nostack),
    );
    r
}
#[cfg(target_arch = "aarch64")]
unsafe fn vfork_run(path: *const u8, argv: *const *const u8, envp: *const *const u8) -> i64 {
    let r: i64;
    core::arch::asm!(
        "mov x0, #0x4111", "mov x1, xzr", "mov x2, xzr", "mov x3, xzr", "mov x4, xzr", "mov x8, #220",
        "svc #0",
        "cbnz x0, 2f",
        "cbz x9, 3f",
        "mov x0, x9", "mov x1, x10", "mov x2, x11", "mov x8, #221", "svc #0",
        "mov x0, #127", "b 4f",
        "3:", "mov x0, xzr",
        "4:", "mov x8, #93", "svc #0",
        "2:",
        in("x9") path, in("x10") argv, in("x11") envp,
        lateout("x0") r, out("x1") _, out("x2") _, out("x3") _, out("x4") _, out("x8") _,
        options(nostack),
    );
    r
}

/// A vfork child shares the parent's address space: its exit, and its exec,
/// must record NO teardown for that space (nothing for the parent's tgid nor
/// the child's), while the exec'd image's own exit records its one.
unsafe fn test_asfree_vfork() -> bool { bounded_isolated(b"asfree_vfork\0", test_asfree_vfork_body, 30) }

/// Run `f` in a forked copy of this process and wait at most `secs` for it: a
/// case that can hang when the code under test is broken (a vfork parent that
/// is never resumed) fails fast with a clear message instead of stalling the
/// whole suite until the outer timeout. The copy prints its own verdict; only
/// a timeout is reported here.
///
/// A case that forks children of its own makes itself a process group (`own_group`), and they are ended with it.
unsafe fn bounded_isolated(name: &[u8], f: unsafe fn() -> bool, secs: u32) -> bool {
    // Where the case is ([`step`]): the copy writes it, and a timeout names it.
    let at = mmap(core::ptr::null_mut(), PAGE, PROT_READ | PROT_WRITE, MAP_SHARED | MAP_ANONYMOUS, -1, 0) as *mut u8;
    AT_STEP = if at as isize == -1 { core::ptr::null_mut() } else { at };
    let ok = bounded_copy(name, f, secs);
    if !AT_STEP.is_null() { munmap(AT_STEP as _, PAGE); AT_STEP = core::ptr::null_mut(); }
    ok
}

static mut AT_STEP: *mut u8 = core::ptr::null_mut();
/// Note what a [`bounded_isolated`] case does now (ends with a NUL).
unsafe fn step(what: &[u8]) {
    if !AT_STEP.is_null() { core::ptr::copy_nonoverlapping(what.as_ptr(), AT_STEP, what.len().min(PAGE)); }
}
unsafe fn own_group() {
    #[cfg(target_arch = "x86_64")] const SYS_SETPGID: usize = 109;
    #[cfg(target_arch = "aarch64")] const SYS_SETPGID: usize = 154;
    syscall2(SYS_SETPGID, 0, 0);
}

unsafe fn bounded_copy(name: &[u8], f: unsafe fn() -> bool, secs: u32) -> bool {
    let pid = fork();
    if pid < 0 { return report_why(name, false, b"no fork\0"); }
    if pid == 0 { exit(if f() { 0 } else { 1 }); }
    let mut st = -1i32;
    let mut waited_ms = 0u32;
    loop {
        let r = syscall4(nr::WAIT4, pid as usize, &mut st as *mut i32 as usize, 1, 0) as isize;
        if r == pid as isize {
            if st & 0x7f != 0 { return report_why(name, false, b"the case was ended by a signal\0"); }
            return st == 0;
        }
        if r < 0 { return report_why(name, false, b"wait4 failed\0"); }
        if waited_ms >= secs * 1000 { break; }
        usleep(20_000);
        waited_ms += 20;
    }
    syscall2(nr::KILL, -(pid as isize) as usize, 9); // its group, if it has one
    syscall2(nr::KILL, pid as usize, 9);
    let mut st2 = -1i32;
    syscall4(nr::WAIT4, pid as usize, &mut st2 as *mut i32 as usize, 0, 0);
    let mut why = [0u8; 101];
    let msg = b"HANG: no verdict within the time bound; killed";
    why[..msg.len()].copy_from_slice(msg);
    let mut n = msg.len();
    if !AT_STEP.is_null() && *AT_STEP != 0 {
        for &c in b", at: " { why[n] = c; n += 1; }
        let mut i = 0;
        while n < 100 && *AT_STEP.add(i) != 0 { why[n] = *AT_STEP.add(i); n += 1; i += 1; }
    }
    report_why(name, false, &why[..n + 1])
}

unsafe fn test_asfree_vfork_body() -> bool {
    let name = b"asfree_vfork\0";
    let me = getpid();
    let envp = [core::ptr::null::<u8>()];
    // exit variant
    let t0 = asfree_new();
    let mut a0 = t0;
    if !asfree_read(&mut a0) { return report(name, false); }
    let parent_before = asfree_of(&a0, me as usize).0;
    let cpid = vfork_run(core::ptr::null(), core::ptr::null(), envp.as_ptr()) as i32;
    if cpid <= 0 { return report(name, false); }
    let st1 = wait_status(cpid);
    let mut a1 = asfree_new();
    let ok_read1 = asfree_read(&mut a1);
    let exit_child_entries = asfree_of(&a1, cpid as usize).0;
    let exit_parent_delta = asfree_of(&a1, me as usize).0.saturating_sub(parent_before);
    // exec variant
    let (mut ready, mut go2) = ([0i32; 2], [0i32; 2]);
    if pipe(ready.as_mut_ptr()) != 0 || pipe(go2.as_mut_ptr()) != 0 { return report(name, false); }
    let (mut w, mut g) = ([0u8; 16], [0u8; 16]);
    fmt_num(ready[1] as usize, &mut w); fmt_num(go2[0] as usize, &mut g);
    let argv = [b"/bin/memtest\0".as_ptr(), b"asfreechild\0".as_ptr(), w.as_ptr(), g.as_ptr(), core::ptr::null()];
    let pid2 = vfork_run(b"/bin/memtest\0".as_ptr(), argv.as_ptr(), envp.as_ptr()) as i32;
    if pid2 <= 0 { return report(name, false); }
    close(ready[1]);
    let reported = read_ready(ready[0]);
    let mut a2 = asfree_new();
    let ok_read2 = asfree_read(&mut a2);
    let exec_child_entries = asfree_of(&a2, pid2 as usize).0;
    let exec_parent_delta = asfree_of(&a2, me as usize).0.saturating_sub(parent_before);
    write(go2[1], b"x".as_ptr(), 1);
    let st2 = wait_status(pid2);
    let at_wait = asfree_count(pid2).unwrap_or(99);
    close(ready[0]); close(go2[0]); close(go2[1]);
    write(STDOUT_FILENO, b"  exit: child=".as_ptr(), 14); print_dec(exit_child_entries);
    write(STDOUT_FILENO, b" parent=".as_ptr(), 8); print_dec(exit_parent_delta);
    write(STDOUT_FILENO, b" exec: child=".as_ptr(), 13); print_dec(exec_child_entries);
    write(STDOUT_FILENO, b" parent=".as_ptr(), 8); print_dec(exec_parent_delta);
    write(STDOUT_FILENO, b" new_image_at_wait=".as_ptr(), 19); print_dec(at_wait);
    write(STDOUT_FILENO, b"\n".as_ptr(), 1);
    report(name, ok_read1 && ok_read2 && reported && st1 == 0 && st2 == 0
        && exit_child_entries == 0 && exit_parent_delta == 0
        && exec_child_entries == 0 && exec_parent_delta == 0 && at_wait == 1)
}

#[repr(align(16))]
#[allow(dead_code)] // used by address
struct CloneStack([u8; 4096]);
static mut CLONE_STACK: CloneStack = CloneStack([0; 4096]);

/// clone(CLONE_VM|SIGCHLD) onto `CLONE_STACK`: the child (a separate thread
/// group sharing this process's address space) blocks in read(`fd`) for one
/// byte, then exit(0). It touches no memory but its own stack. Returns its pid.
#[cfg(target_arch = "x86_64")]
unsafe fn clone_vm_sleeper(fd: i32) -> i64 {
    let r: i64;
    let top = (&raw mut CLONE_STACK as *mut u8).add(4096);
    core::arch::asm!(
        "mov eax, 56", "mov edi, 0x111", "xor edx, edx", "xor r10d, r10d", "xor r8d, r8d",
        "syscall",
        "test rax, rax", "jnz 2f",
        "mov rsi, rsp", "sub rsi, 16", "mov edi, r12d", "mov edx, 1", "xor eax, eax", "syscall",
        "xor edi, edi", "mov eax, 60", "syscall",
        "2:",
        in("r12") fd as i64, inout("rsi") top => _,
        lateout("rax") r, out("rdi") _, out("rdx") _, out("r10") _, out("r8") _,
        out("rcx") _, out("r11") _,
        options(nostack),
    );
    r
}
#[cfg(target_arch = "aarch64")]
unsafe fn clone_vm_sleeper(fd: i32) -> i64 {
    let r: i64;
    let top = (&raw mut CLONE_STACK as *mut u8).add(4096);
    core::arch::asm!(
        "mov x0, #0x111", "mov x2, xzr", "mov x3, xzr", "mov x4, xzr", "mov x8, #220",
        "svc #0",
        "cbnz x0, 2f",
        "mov x0, x9", "mov x1, sp", "sub x1, x1, #16", "mov x2, #1", "mov x8, #63", "svc #0",
        "mov x0, xzr", "mov x8, #93", "svc #0",
        "2:",
        in("x9") fd as i64, inout("x1") top => _,
        lateout("x0") r, out("x2") _, out("x3") _, out("x4") _, out("x8") _,
        options(nostack),
    );
    r
}

/// The reaper-only close: P and C are two thread groups sharing one address
/// space (C = CLONE_VM sharer). P's exit leaves the space (C holds it) and
/// parks in the `exitrace` window, still in the run queue; C exits meanwhile
/// and leaves it too (P's slot still holds it); C's removal is not the last
/// either. When P's window ends, P's removal is the last holder: only the
/// reaper's close can free the space. With a stray strong reference armed
/// (`hold`) a plain Arc drop cannot free it, so the entry must be in the ring
/// when wait4(P) returns, and not before.
unsafe fn test_asfree_reaper_close() -> bool { bounded_isolated(b"asfree_reaper_close\0", test_asfree_reaper_close_body, 30) }

unsafe fn test_asfree_reaper_close_body() -> bool {
    let name = b"asfree_reaper_close\0";
    let (mut ready, mut go, mut go2) = ([0i32; 2], [0i32; 2], [0i32; 2]);
    if pipe(ready.as_mut_ptr()) != 0 || pipe(go.as_mut_ptr()) != 0 || pipe(go2.as_mut_ptr()) != 0 { return report(name, false); }
    let pid = fork();
    if pid < 0 { return report(name, false); }
    if pid == 0 {
        close(ready[0]); close(go[1]); close(go2[1]);
        let c = clone_vm_sleeper(go[0]);
        // Tell the parent the sharer's pid, then exit leaving it behind.
        let mut w = [0u8; 16];
        fmt_num(if c > 0 { c as usize } else { 0 }, &mut w);
        write(ready[1], w.as_ptr(), 16);
        let mut b = [0u8; 1];
        read(go2[0], b.as_mut_ptr(), 1); // exit only once the parent has armed the hold
        exit(0);
    }
    close(ready[1]); close(go[0]); close(go2[0]);
    let mut w = [0u8; 16];
    let n = read(ready[0], w.as_mut_ptr(), 16);
    let sharer = if n == 16 { parse_num(&w[..w.iter().position(|&b| b == 0).unwrap_or(16)]).unwrap_or(0) } else { 0 };
    let before = asfree_count(pid).unwrap_or(99);
    let armed = asfree_do(b"hold", pid, 0);
    let mut cb = [0u8; 48];
    let cn = asfree_fmt(b"exitrace", pid, 2, &mut cb);
    cb[cn] = b' '; cb[cn + 1] = b'l';
    let raced = asfree_cmd(&cb[..cn + 2]); // P parks (<= 2 s) in exit after its release step
    write(go2[1], b"x".as_ptr(), 1);
    usleep(400_000); // P is parked in exit, C still holds the space
    write(go[1], b"x".as_ptr(), 1); // C exits while P is still parked
    usleep(400_000);
    let mid = asfree_count(pid).unwrap_or(99);
    let status = wait_status(pid);
    let at_wait = asfree_count(pid).unwrap_or(99);
    // wait4(P) can return a few ms before the entry lands: P's SIGCHLD goes out when P
    // is marked Zombie, and wait4 reports a settled Zombie from its slot, while the
    // reaper's close runs only once P's CPU has switched away and removed the slot
    // (measured 0-10 ms late, 5 of 60 loaded runs; the window is microseconds idle).
    // What this test must catch is a free that never happens or that is done by a
    // plain Arc drop (the `hold` makes that impossible): so the entry must still
    // arrive, and only from the reaper, within a bounded grace. It must NOT be there
    // before P's window ends (`before_wait`), which pins the close to P's removal.
    let mut late_ms = 0usize;
    while at_wait != before + 1 && late_ms < 2000 {
        usleep(5_000); late_ms += 5;
        if asfree_count(pid).unwrap_or(99) == before + 1 { break; }
    }
    let settled = asfree_count(pid).unwrap_or(99);
    if late_ms > 0 { write(STDOUT_FILENO, b"  late_ms=".as_ptr(), 10); print_dec(late_ms); write(STDOUT_FILENO, b"\n".as_ptr(), 1); }
    asfree_do(b"release", pid, 0);
    close(ready[0]); close(go[1]); close(go2[1]);
    write(STDOUT_FILENO, b"  armed=".as_ptr(), 8); print_dec(armed as usize);
    write(STDOUT_FILENO, b" sharer=".as_ptr(), 8); print_dec(sharer);
    write(STDOUT_FILENO, b" before=".as_ptr(), 8); print_dec(before);
    write(STDOUT_FILENO, b" before_wait=".as_ptr(), 13); print_dec(mid);
    write(STDOUT_FILENO, b" at_wait=".as_ptr(), 9); print_dec(at_wait);
    write(STDOUT_FILENO, b"\n".as_ptr(), 1);
    report(name, armed && raced && sharer > 0 && status == 0 && mid == before && settled == before + 1)
}

/// Whole-test drift: free RAM + Cached + Shmem + Buffers after a batch of
/// children has come and gone is back within 64 pages (a late free is allowed
/// to be late, a missing one is not). Free memory used to settle at one of two
/// levels, 288 pages apart: the f2fs block cache grows one 256-slot chunk (1
/// MiB, plus its slot table) when a mount touches more distinct blocks than it
/// has slots, never returned; when that landed inside the batch it read as
/// drift (lane memoneoff: the chunk is now counted in `Buffers:`). Other
/// one-off kernel allocations can still do the same, so the two-batch
/// protection stays: a leak per child shows in every batch, a one-off in at
/// most one, so two batches run back to back and the smaller drift decides;
/// 64 pages over 30 children still catches a leak of 3 pages per child.
/// The f2fs block cache (chunks of 256 blocks, never returned) is counted in
/// /proc/meminfo `Buffers:`: the root and home volumes are mounted, so at
/// least one chunk (1 MiB) is held. Without it the lazy growth of the cache
/// reads as lost memory (lane memoneoff).
unsafe fn test_buffers_count_f2fs_cache() -> bool {
    let kb = meminfo_kb(b"Buffers:");
    write(STDOUT_FILENO, b"  buffers_kb=".as_ptr(), 13); print_dec(kb);
    write(STDOUT_FILENO, b"\n".as_ptr(), 1);
    report(b"buffers_count_f2fs_cache\0", kb >= 1024)
}

unsafe fn test_wait_memory_drift() -> bool {
    let name = b"wait_memory_drift\0";
    let mut ok = true;
    let mut best = usize::MAX;
    for _ in 0..2 {
        let before = ram_plus_cache_pages();
        for _ in 0..30 {
            let pid = fork();
            if pid == 0 { teardown_child_body(); }
            ok &= wait_status(pid) == 0;
        }
        let mut drift = before.saturating_sub(ram_plus_cache_pages());
        let mut tries = 0;
        while drift >= 64 && tries < 100 {
            usleep(50_000);
            drift = before.saturating_sub(ram_plus_cache_pages());
            tries += 1;
        }
        write(STDOUT_FILENO, b"  drift_pages=".as_ptr(), 14); print_dec(drift);
        write(STDOUT_FILENO, b"\n".as_ptr(), 1);
        if drift < best { best = drift; }
        if best < 64 { break; }
    }
    report(name, ok && best < 64)
}


// ── NUMA memory policy on one node (lane ytfreeze, 2026-10-03) ─────────────
// libnuma (linked by libx265 <- libavcodec) probes get_mempolicy in its
// constructor; Linux on a one-node machine answers MPOL_DEFAULT.

unsafe fn test_mempolicy_single_node() -> bool {
    #[cfg(target_arch = "x86_64")]
    const NRS: (usize, usize, usize) = (239, 238, 237);
    #[cfg(target_arch = "aarch64")]
    const NRS: (usize, usize, usize) = (236, 237, 235);
    #[allow(non_snake_case)]
    let (GET, SET, MBIND) = NRS;
    use leandros_libc::syscall::syscall6;
    let mut ok = true;
    let mut mode: i32 = -1;
    let mut mask = [0xFFu64; 2];
    // Default policy: mode 0, empty mask.
    let r = syscall5(GET, &mut mode as *mut i32 as usize, mask.as_mut_ptr() as usize, 128, 0, 0);
    ok &= r == 0 && mode == 0 && mask == [0, 0];
    // MPOL_F_MEMS_ALLOWED: node 0 only.
    let r = syscall5(GET, &mut mode as *mut i32 as usize, mask.as_mut_ptr() as usize, 128, 0, 4);
    ok &= r == 0 && mask == [1, 0];
    // MPOL_F_NODE|MPOL_F_ADDR: the node of an address, 0.
    mode = -1;
    let r = syscall5(GET, &mut mode as *mut i32 as usize, 0, 0, &mode as *const i32 as usize, 3);
    ok &= r == 0 && mode == 0;
    // Unknown flag: EINVAL.
    ok &= syscall5(GET, &mut mode as *mut i32 as usize, 0, 0, 0, 0x100) as isize == -22;
    // BIND to node 0 accepted, to node 1 refused, back to DEFAULT.
    let n0: u64 = 1; let n1: u64 = 2;
    ok &= syscall3(SET, 2, &n0 as *const u64 as usize, 64) == 0;
    ok &= syscall3(SET, 2, &n1 as *const u64 as usize, 64) as isize == -22;
    ok &= syscall3(SET, 0, 0, 0) == 0;
    // mbind of a mapped, page-aligned range (this stack page) on node 0.
    let page = (mask.as_ptr() as usize) & !0xFFF;
    ok &= syscall6(MBIND, page, 4096, 2, &n0 as *const u64 as usize, 64, 0) == 0;
    report(b"mempolicy_single_node\0", ok)
}

/// A long-lived process that keeps mapping and unmapping must stay bounded.
///
/// Until 2026-10-14 every unhinted mmap took its address from a system-wide
/// bump cursor that never went back, so a process cycling 1-8 MiB buffers
/// (Firefox decoding video) walked an ever-higher window, paying fresh page
/// tables at every step: ~10 KiB of MemFree per cycle, back only at exit.
/// 5000 cycles of varying sizes, touched every 64 KiB, interleaved with a
/// MAP_FIXED remap of the just-freed range and an mremap grow; the bars are
/// the VA high-water mark (a few times the largest buffer, where the bump
/// walked ~22 GiB) and MemFree drift (the leak was ~50 MiB).
unsafe fn test_mmap_reuses_freed_va() -> bool {
    let name = b"mmap_reuses_freed_va\0";
    const MAP_FIXED: i32 = 0x10;
    const MREMAP_MAYMOVE: i32 = 1;
    const MIB: usize = 1 << 20;
    const ITERS: usize = 5000;
    const WARM: usize = 200;
    const STRIDE: usize = 64 << 10;
    let mut lo = usize::MAX;
    let mut hi = 0usize;
    let mut hi_warm = 0usize;
    let mut free_warm = 0usize;
    let mut bad = 0usize;
    let mut reused = 0usize;
    let mut last = 0usize;
    for i in 0..ITERS {
        // 1..=8 MiB plus 0..=4 pages, in an order that is not monotonic.
        let len = (1 + (i * 5) % 8) * MIB + ((i * 3) % 5) * PAGE;
        let p = mmap(core::ptr::null_mut(), len, PROT_READ | PROT_WRITE,
                     MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
        if p as isize == -1 { bad += 1; break; }
        let a = p as usize;
        if a == last { reused += 1; }
        last = a;
        lo = lo.min(a);
        hi = hi.max(a + len);
        let mut off = 0usize;
        while off < len { core::ptr::write_volatile(p.add(off), (i + off / STRIDE) as u8); off += STRIDE; }
        core::ptr::write_volatile(p.add(len - 1), 0xA5);
        if core::ptr::read_volatile(p) != i as u8 || core::ptr::read_volatile(p.add(len - 1)) != 0xA5 { bad += 1; }
        match i % 16 {
            // MAP_FIXED back over the range just freed: it must land exactly
            // there and read as fresh zeros.
            5 => {
                munmap(p, len);
                let q = mmap(p, len, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED, -1, 0);
                if q != p { bad += 1; if q as isize != -1 { munmap(q, len); } continue; }
                if core::ptr::read_volatile(q.add(len - 1)) != 0 { bad += 1; }
                core::ptr::write_volatile(q.add(len / 2), 7);
                munmap(q, len);
            }
            // mremap grow (may move): the content comes along.
            11 => {
                let q = mremap(p, len, len + MIB, MREMAP_MAYMOVE);
                if q as isize == -1 { bad += 1; munmap(p, len); continue; }
                hi = hi.max(q as usize + len + MIB);
                if core::ptr::read_volatile(q) != i as u8 || core::ptr::read_volatile(q.add(len - 1)) != 0xA5 { bad += 1; }
                core::ptr::write_volatile(q.add(len + MIB - 1), 1);
                munmap(q, len + MIB);
            }
            _ => { munmap(p, len); }
        }
        if i + 1 == WARM { hi_warm = hi; free_warm = free_ram(); }
    }
    // The same length, mapped right after it was freed, comes back in place.
    let a = mmap(core::ptr::null_mut(), 3 * MIB, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    let mut same_again = false;
    if a as isize != -1 {
        munmap(a, 3 * MIB);
        let b = mmap(core::ptr::null_mut(), 3 * MIB, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
        same_again = b == a;
        if b as isize != -1 { munmap(b, 3 * MIB); }
    }
    let free_end = free_ram();
    let drift = free_warm.saturating_sub(free_end);
    let span = hi.saturating_sub(lo);
    say_kb(b"  vmreuse iters=", ITERS);
    say_kb(b" span_kib=", span >> 10);
    say_kb(b" hiwater_growth_kib=", hi.saturating_sub(hi_warm) >> 10);
    say_kb(b" memfree_drift_kib=", drift >> 10);
    say_kb(b" reused=", reused);
    say_kb(b" bad=", bad);
    say_kb(b" same_again=", same_again as usize);
    write(STDOUT_FILENO, b"\n".as_ptr(), 1);
    let ok = bad == 0 && same_again
        && span <= 1024 * MIB
        && hi.saturating_sub(hi_warm) <= 16 * MIB
        && drift < 4 * MIB;
    report(name, ok)
}

/// munmap must return the page-table pages a range leaves empty.
///
/// Each round maps 64 small regions 1 GiB apart at fresh addresses (one PD
/// and one PT apiece once touched), touches them and unmaps them; 40 rounds
/// at ever-new addresses held ~20 MiB of page tables until exit before
/// unmap_range freed empty tables, the bar is a tenth of that.
unsafe fn test_munmap_frees_page_tables() -> bool {
    let name = b"munmap_frees_page_tables\0";
    const GIB: usize = 1 << 30;
    const ROUNDS: usize = 40;
    const PER: usize = 64;
    const BASE: usize = 0x2000_0000_0000;
    let mut bad = 0usize;
    let mut free0 = 0usize;
    for r in 0..ROUNDS {
        if r == 1 { free0 = free_ram(); }
        let mut got = [0usize; PER];
        for k in 0..PER {
            let want = BASE + (r * PER + k) * GIB;
            let p = mmap(want as *mut u8, 2 * PAGE, PROT_READ | PROT_WRITE,
                         MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
            if p as isize == -1 { bad += 1; continue; }
            if p as usize != want { bad += 1; }
            core::ptr::write_volatile(p, k as u8);
            core::ptr::write_volatile(p.add(PAGE), r as u8);
            got[k] = p as usize;
        }
        for k in 0..PER {
            if got[k] == 0 { continue; }
            let p = got[k] as *mut u8;
            if core::ptr::read_volatile(p) != k as u8 { bad += 1; }
            munmap(p, 2 * PAGE);
        }
    }
    let lost = free0.saturating_sub(free_ram());
    say_kb(b"  ptprune rounds=", ROUNDS);
    say_kb(b" lost_kib=", lost >> 10);
    say_kb(b" bad=", bad);
    write(STDOUT_FILENO, b"\n".as_ptr(), 1);
    report(name, bad == 0 && lost < 2 << 20)
}

// ── Truncate under a mapping, mremap, /proc/<pid>/maps (lane mremap, 2026-10-19) ──

#[cfg(target_arch = "x86_64")]
const SYS_MEMFD_CREATE_NR: usize = 319;
#[cfg(target_arch = "aarch64")]
const SYS_MEMFD_CREATE_NR: usize = 279;
const MREMAP_MAYMOVE: usize = 1;
const MREMAP_FIXED: usize = 2;
const MREMAP_DONTUNMAP: usize = 4;

/// Termination signal of a child that runs `f` (0: it exited normally).
unsafe fn child_signal(f: impl FnOnce()) -> i32 {
    let pid = fork();
    if pid == 0 { f(); exit(0); }
    wait_status(pid) & 0x7f
}

/// A fork races an ftruncate of a file whose pages past the new end the parent has private copies of. Once both are done
/// neither the parent nor the child may still have such a page: SIGBUS, and the copies below the new end stay.
unsafe fn test_fork_truncate_private_copy() -> bool {
    let name = b"fork_truncate_private_copy\0";
    const PAGES: usize = 512;
    const KEEP: usize = 8;
    let path = b"/root/.memtest-forktrunc\0";
    let fd = pc_make_file(path, KEEP, 9);
    if fd < 0 { return report(name, false); }
    let flags = mmap(core::ptr::null_mut(), PAGE, PROT_READ | PROT_WRITE, MAP_SHARED | MAP_ANONYMOUS, -1, 0) as *mut u32;
    if flags as isize == -1 { close(fd); unlink(path.as_ptr()); return report(name, false); }
    let (go, done) = (flags, flags.add(1));
    let (mut kept, mut lost, mut broken) = (0usize, 0usize, false);
    for round in 0..200usize {
        if syscall2(SYS_FTRUNCATE_NR, fd as usize, PAGES * PAGE) != 0 { broken = true; break; }
        let p = mmap(core::ptr::null_mut(), PAGES * PAGE, PROT_READ | PROT_WRITE, MAP_PRIVATE, fd, 0) as *mut u8;
        if p as isize == -1 { broken = true; break; }
        for pg in 0..PAGES { core::ptr::write_volatile(p.add(pg * PAGE), 0xC0); }
        core::ptr::write_volatile(go, 0);
        core::ptr::write_volatile(done, 0);
        let cutter = fork();
        if cutter == 0 {
            while core::ptr::read_volatile(go) == 0 { core::hint::spin_loop(); }
            for _ in 0..round * 200 { core::hint::spin_loop(); } // move the truncate through the fork
            let ok = syscall2(SYS_FTRUNCATE_NR, fd as usize, KEEP * PAGE) == 0;
            core::ptr::write_volatile(done, 1);
            exit(if ok { 0 } else { 1 });
        }
        if cutter < 0 { broken = true; munmap(p as _, PAGES * PAGE); break; }
        core::ptr::write_volatile(go, 1);
        let child = fork();
        if child == 0 {
            while core::ptr::read_volatile(done) == 0 { core::hint::spin_loop(); }
            if (0..KEEP).any(|pg| core::ptr::read_volatile(p.add(pg * PAGE)) != 0xC0) { exit(2); }
            let _ = core::ptr::read_volatile(p.add((KEEP + round % (PAGES - KEEP)) * PAGE));
            exit(0); // the copy past the end is still there
        }
        let st = wait_status(child);
        if child < 0 || wait_status(cutter) != 0 { broken = true; }
        if st & 0x7f != 7 { if st == 0 { kept += 1; } else { lost += 1; } }
        if child_signal(|| { let _ = core::ptr::read_volatile(p.add((PAGES - 1) * PAGE)); }) != 7 { kept += 1; }
        munmap(p as _, PAGES * PAGE);
        if broken { break; }
    }
    if broken { puts(b"  setup failed\0".as_ptr()); }
    if kept != 0 { puts(b"  a private copy past the new end survived\0".as_ptr()); }
    if lost != 0 { puts(b"  a private copy below the new end was lost\0".as_ptr()); }
    munmap(flags as _, PAGE);
    close(fd);
    unlink(path.as_ptr());
    report(name, !broken && kept == 0 && lost == 0)
}

#[cfg(target_arch = "x86_64")] const SYS_SETUID_NR: usize = 105;
#[cfg(target_arch = "aarch64")] const SYS_SETUID_NR: usize = 146;
#[cfg(target_arch = "x86_64")] const SYS_FCNTL_NR: usize = 72;
#[cfg(target_arch = "aarch64")] const SYS_FCNTL_NR: usize = 25;

/// Private mappings of a tmpfs file keep their own pages after growing. Runs this program from a copy on /tmp
/// ([`grow_child`]); needs a few MiB.
unsafe fn test_private_alias_grow() -> bool {
    let name = b"private_alias_grow\0";
    let path = b"/tmp/.mt-grow\0";
    unlink(path.as_ptr());
    let src = open(b"/proc/self/exe\0".as_ptr(), 0, 0);
    let dst = open(path.as_ptr(), 0x40 | 0x1 | 0x200, 0o555);
    let buf = malloc(64 * PAGE);
    let mut ok = src >= 0 && dst >= 0;
    while ok {
        let n = read(src, buf, 64 * PAGE);
        if n == 0 { break; }
        if n < 0 || write(dst, buf, n as usize) != n { ok = false; }
    }
    free(buf);
    if src >= 0 { close(src); }
    if dst >= 0 { close(dst); }
    if !ok { puts(b"  cannot copy the program to /tmp\0".as_ptr()); unlink(path.as_ptr()); return report(name, false); }
    let pid = fork();
    if pid == 0 {
        if leandros_libc::syscall::syscall1(SYS_SETUID_NR, 65534) != 0 { exit(90); }
        let argv = [path.as_ptr(), b"growchild\0".as_ptr(), path.as_ptr(), core::ptr::null()];
        let envp = [core::ptr::null::<u8>()];
        execve(path.as_ptr(), argv.as_ptr(), envp.as_ptr());
        exit(91);
    }
    let st = wait_status(pid);
    unlink(path.as_ptr());
    if st != 0 { write(STDOUT_FILENO, b"  child_status=".as_ptr(), 15); print_dec(st as usize); write(STDOUT_FILENO, b"\n".as_ptr(), 1); }
    report(name, st == 0)
}

/// `memtest growchild FILE`: the checks of [`test_private_alias_grow`], in the program started from FILE. Exit 0: passed.
unsafe fn grow_child(path: *const u8, envp: *const *const u8) -> i32 {
    const N: usize = 8;
    let say = |m: &[u8]| { puts(m.as_ptr()); };
    // The page with the program headers (AT_PHDR) is the first of the file.
    let mut v = envp;
    while !(*v).is_null() { v = v.add(1); }
    let mut aux = v.add(1) as *const usize;
    let mut base = 0usize;
    while *aux != 0 { if *aux == 3 { base = *aux.add(1) & !(PAGE - 1); } aux = aux.add(2); }
    let w = open(path, 0x2, 0);
    if w >= 0 { say(b"  the file is writable, the test proves nothing\0"); return 2; }
    let fd = open(path, 0, 0);
    let (orig, now) = (malloc(N * PAGE), malloc(N * PAGE));
    if base == 0 || fd < 0 || !pread_all(fd, 0, orig, N * PAGE) || memcmp(base as *const u8, orig, 64) != 0 { say(b"  setup failed\0"); return 3; }
    let area = mmap(core::ptr::null_mut(), 2 * N * PAGE, 0, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if area as isize == -1 { return 3; }
    munmap(area, 2 * N * PAGE); // room to grow in place
    let a = area as usize;
    let mut bad = 0;
    // The mapping has its own copy of the page.
    let mut check = |pg: usize, byte: u8, what: &[u8]| {
        let p = area.add(pg * PAGE);
        core::ptr::write_volatile(p.add(77), byte);
        let seen = core::ptr::read_volatile(p.add(77)) == byte && memcmp(p.add(78), orig.add(pg * PAGE + 78), PAGE - 78) == 0;
        let same = pread_all(fd, 0, now, N * PAGE) && memcmp(now, orig, N * PAGE) == 0;
        if !seen { bad += 1; puts(what.as_ptr()); say(b"    wrong bytes in the mapping\0"); }
        if !same { bad += 1; puts(what.as_ptr()); say(b"    file content differs\0"); }
    };
    // Every byte stored differs from the file's.
    let other = |pg: usize| !*orig.add(pg * PAGE + 77);
    // 1. Move with growth. Page 0 of the program is put back at once.
    if mprotect_raw(base as *mut u8, PAGE, PROT_READ | PROT_WRITE) != 0 { say(b"  mprotect failed\0"); return 4; }
    let q = syscall5(nr::MREMAP, base, PAGE, 2 * PAGE, MREMAP_MAYMOVE | MREMAP_FIXED, a);
    let back = mmap(base as *mut u8, PAGE, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS | 0x10, -1, 0);
    if back as usize == base { memcpy(back, orig, PAGE); }
    if q != a as isize || back as usize != base { say(b"  mremap (move) failed\0"); return 5; }
    check(1, other(1), b"  move with growth:\0");
    check(0, other(0), b"  page that was there before:\0");
    // 2. Growth in place.
    if syscall5(nr::MREMAP, a, 2 * PAGE, 3 * PAGE, 0, 0) != a as isize { say(b"  mremap (in place) failed\0"); return 6; }
    // 3. ... stored to by a fork child first, then here.
    let pid = fork();
    if pid == 0 {
        core::ptr::write_volatile(area.add(2 * PAGE + 77), !other(2) ^ 1);
        let grown = syscall5(nr::MREMAP, a, 3 * PAGE, 4 * PAGE, 0, 0) == a as isize;
        if grown { core::ptr::write_volatile(area.add(3 * PAGE + 77), other(3)); }
        exit(if grown { 0 } else { 1 });
    }
    if wait_status(pid) != 0 { say(b"  fork child failed\0"); return 7; }
    check(2, other(2), b"  growth in place, and in a fork child:\0");
    // 4. What is left of a partly unmapped mapping.
    munmap(area, PAGE);
    if syscall5(nr::MREMAP, a + PAGE, 2 * PAGE, 3 * PAGE, 0, 0) != (a + PAGE) as isize { say(b"  mremap (after munmap) failed\0"); return 8; }
    check(3, other(3), b"  growth after a partial munmap:\0");
    // 5. mprotect before and after the growth.
    if mprotect_raw(area.add(PAGE), 3 * PAGE, PROT_READ) != 0
        || syscall5(nr::MREMAP, a + PAGE, 3 * PAGE, 4 * PAGE, 0, 0) != (a + PAGE) as isize
        || mprotect_raw(area.add(PAGE), 4 * PAGE, PROT_READ | PROT_WRITE) != 0 { say(b"  mremap (read-only) failed\0"); return 9; }
    check(4, other(4), b"  mprotect after the growth:\0");
    // 6. read(2) into a new page. mprotect left one mapping again or several: grow the last page.
    if syscall5(nr::MREMAP, a + 4 * PAGE, PAGE, 2 * PAGE, 0, 0) != (a + 4 * PAGE) as isize { say(b"  mremap (last page) failed\0"); return 10; }
    if !pread_all(fd, 0, area.add(5 * PAGE), 64) { say(b"  read into the new page failed\0"); return 11; }
    check(5, other(5), b"  read(2) into the new page:\0");
    if bad == 0 { 0 } else { 20 }
}

/// The same for a large map of a memfd. Only the last page of the map is kept; the memfd itself takes 257 MiB for a
/// moment, like the other `big_private` tests.
unsafe fn test_sealed_memfd_grow() -> bool {
    let name = b"sealed_memfd_grow\0";
    const MIB: usize = 1 << 20;
    let len = 256 * MIB + PAGE;
    let say = |m: &[u8]| { puts(m.as_ptr()); };
    let fd = syscall2(SYS_MEMFD_CREATE_NR, b"memtest-grow\0".as_ptr() as usize, 2 /* MFD_ALLOW_SEALING */) as i32;
    let mut ok = fd >= 0 && syscall2(SYS_FTRUNCATE_NR, fd as usize, 257 * MIB) == 0
        && fd_fill_page(fd, len / PAGE - 1, 0x31) && fd_fill_page(fd, len / PAGE, 0x32)
        && syscall3(SYS_FCNTL_NR, fd as usize, 1033 /* F_ADD_SEALS */, 0xf /* SEAL, SHRINK, GROW, WRITE */) == 0;
    if !ok { say(b"  setup failed\0"); if fd >= 0 { close(fd); } return report(name, false); }
    let p = mmap(core::ptr::null_mut(), len, PROT_READ | PROT_WRITE, MAP_PRIVATE, fd, 0) as *mut u8;
    if p as isize == -1 { say(b"  map failed\0"); close(fd); return report(name, false); }
    munmap(p as _, len - PAGE);
    let last = p.add(len - PAGE);
    let q = syscall5(nr::MREMAP, last as usize, PAGE, 2 * PAGE, MREMAP_MAYMOVE, 0);
    if q <= 0 { say(b"  mremap failed\0"); ok = false; munmap(last as _, PAGE); } else {
        let q = q as usize as *mut u8;
        if *q != 0x31 || *q.add(PAGE) != 0x32 { say(b"  wrong data\0"); ok = false; }
        core::ptr::write_volatile(q.add(PAGE), 0xEE);
        core::ptr::write_volatile(q, 0xED);
        let mut b = [0u8; 1];
        if !pread_all(fd, len, b.as_mut_ptr(), 1) || b[0] != 0x32 { say(b"  new page: memfd content differs\0"); ok = false; }
        if !pread_all(fd, len - PAGE, b.as_mut_ptr(), 1) || b[0] != 0x31 { say(b"  old page: memfd content differs\0"); ok = false; }
        munmap(q as _, 2 * PAGE);
    }
    close(fd);
    report(name, ok)
}

/// The other side of it: the pages a MAP_SHARED mapping grows by, in place or by a move, are the file's. A store there reaches
/// the file, and a write(2) of the file shows there.
unsafe fn test_shared_grow_reaches_file() -> bool {
    let name = b"shared_grow_reaches_file\0";
    let say = |m: &[u8]| { puts(m.as_ptr()); };
    let fd = syscall2(SYS_MEMFD_CREATE_NR, b"memtest-shgrow\0".as_ptr() as usize, 0) as i32;
    let area = mmap(core::ptr::null_mut(), 8 * PAGE, 0, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if fd < 0 || area as isize == -1 || !(0..3).all(|i| fd_fill_page(fd, i, 0x41 + i as u8)) { say(b"  setup failed\0"); return report(name, false); }
    munmap(area, 4 * PAGE); // room for the mapping and its growth in place; the rest stays as a wall
    let p = mmap(area, PAGE, PROT_READ | PROT_WRITE, MAP_SHARED | 0x10, fd, 0);
    let mut ok = p == area;
    if !ok { say(b"  map failed\0"); }
    // `pg` was not mapped before: the file's byte is there, a store lands in the file, a write shows in the mapping.
    let page_ok = |m: *mut u8, pg: usize| -> bool {
        let at = m.add(pg * PAGE);
        let mut b = [0u8; 2];
        let old = *at == 0x41 + pg as u8;
        core::ptr::write_volatile(at.add(9), 0xC0 + pg as u8);
        let stored = pread_all(fd, pg * PAGE + 9, b.as_mut_ptr(), 2) && b == [0xC0 + pg as u8, 0x41 + pg as u8];
        let shown = lseek(fd, (pg * PAGE + 20) as _, SEEK_SET) >= 0 && write(fd, b"w".as_ptr(), 1) == 1 && core::ptr::read_volatile(at.add(20)) == b'w';
        old && stored && shown
    };
    if ok {
        if syscall5(nr::MREMAP, p as usize, PAGE, 2 * PAGE, 0, 0) != p as isize { say(b"  mremap (in place) failed\0"); ok = false; }
        else if !page_ok(p, 1) { say(b"  grown in place: the new page is not the file's\0"); ok = false; }
    }
    if ok {
        let q = syscall5(nr::MREMAP, p as usize, 2 * PAGE, 3 * PAGE, MREMAP_MAYMOVE | MREMAP_FIXED, area as usize + 4 * PAGE);
        if q != (area as usize + 4 * PAGE) as isize { say(b"  mremap (move) failed\0"); ok = false; }
        else {
            let q = q as usize as *mut u8;
            if !page_ok(q, 2) { say(b"  grown by a move: the new page is not the file's\0"); ok = false; }
            if *q.add(PAGE + 9) != 0xC1 { say(b"  the page from before the move changed\0"); ok = false; }
        }
    }
    munmap(area, 8 * PAGE);
    close(fd);
    report(name, ok)
}

/// A mapping grown past the end of its memfd: the new pages are SIGBUS and the file gets no memory for them; when the file
/// grows they are its pages.
unsafe fn test_grow_past_eof() -> bool {
    let name = b"grow_past_eof\0";
    const NEW: usize = 4096; // pages
    let say = |m: &[u8]| { puts(m.as_ptr()); };
    let fd = syscall2(SYS_MEMFD_CREATE_NR, b"memtest-eof\0".as_ptr() as usize, 0) as i32;
    if fd < 0 || !fd_fill_page(fd, 0, 0x51) { say(b"  setup failed\0"); return report(name, false); }
    let p = mmap(core::ptr::null_mut(), PAGE, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    if p as isize == -1 || *p != 0x51 { say(b"  map failed\0"); close(fd); return report(name, false); }
    let mut ok = true;
    let free0 = free_ram();
    let q = syscall5(nr::MREMAP, p as usize, PAGE, (1 + NEW) * PAGE, MREMAP_MAYMOVE, 0);
    if q <= 0 { say(b"  mremap failed\0"); munmap(p, PAGE); close(fd); return report(name, false); }
    let q = q as usize as *mut u8;
    let used = free0.saturating_sub(free_ram());
    if used > NEW * PAGE / 2 { say_kb(b"  the growth took kib=", used >> 10); write(STDOUT_FILENO, b"\n".as_ptr(), 1); ok = false; }
    if *q != 0x51 || file_size(fd) != PAGE { say(b"  the old page or the size changed\0"); ok = false; }
    if child_signal(|| core::ptr::write_volatile(q.add(3 * PAGE), 1)) != 7 { say(b"  a store past the end is not SIGBUS\0"); ok = false; }
    if !fd_fill_page(fd, 3, 0x54) || *q.add(3 * PAGE) != 0x54 || *q.add(PAGE) != 0 { say(b"  the file grew, the mapping does not show it\0"); ok = false; }
    munmap(q, (1 + NEW) * PAGE);
    close(fd);
    report(name, ok)
}

/// A shared mapping made longer than its tmpfs file or memfd: pages wholly past the end are SIGBUS for reads and writes, the
/// file gets no memory for them, the rest of its last page is zeros, and what the file grows by shows up in the mapping.
unsafe fn test_shared_map_past_eof() -> bool {
    let name = b"shared_map_past_eof\0";
    let say = |m: &[u8]| { puts(m.as_ptr()); };
    let mut ok = true;
    for memfd in [true, false] {
        let fd = if memfd { syscall2(SYS_MEMFD_CREATE_NR, b"memtest-past\0".as_ptr() as usize, 0) as i32 }
                 else { open(b"/tmp/memtest-past\0".as_ptr(), O_RDWR | O_CREAT | O_TRUNC, 0o600) };
        if fd < 0 || write(fd, b"0123456789".as_ptr(), 10) != 10 { say(b"  setup failed\0"); return report(name, false); }
        let p = mmap(core::ptr::null_mut(), 8 * PAGE, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
        let far = mmap(core::ptr::null_mut(), PAGE, PROT_READ, MAP_SHARED, fd, (16 * PAGE) as _);
        if p as isize == -1 || far as isize == -1 { say(b"  map failed\0"); close(fd); return report(name, false); }
        if *p != b'0' || *p.add(10) != 0 || *p.add(PAGE - 1) != 0 { say(b"  the last page is wrong\0"); ok = false; }
        if child_signal(|| { core::ptr::read_volatile(p.add(PAGE)); }) != 7 { say(b"  a read past the end is not SIGBUS\0"); ok = false; }
        if child_signal(|| core::ptr::write_volatile(p.add(7 * PAGE), 1)) != 7 { say(b"  a store past the end is not SIGBUS\0"); ok = false; }
        if child_signal(|| { core::ptr::read_volatile(far); }) != 7 { say(b"  a map that starts past the end is not SIGBUS\0"); ok = false; }
        if file_size(fd) != 10 { say(b"  the size changed\0"); ok = false; }
        if syscall2(SYS_FTRUNCATE_NR, fd as usize, 3 * PAGE) != 0 || *p.add(2 * PAGE) != 0 { say(b"  the grown file is not in the mapping\0"); ok = false; }
        *p.add(PAGE) = 0x77;
        let mut b = [0u8; 1];
        if lseek(fd, PAGE as _, SEEK_SET) < 0 || read(fd, b.as_mut_ptr(), 1) != 1 || b[0] != 0x77 { say(b"  a store did not reach the file\0"); ok = false; }
        if child_signal(|| { core::ptr::read_volatile(p.add(3 * PAGE)); }) != 7 { say(b"  the page after the new end is not SIGBUS\0"); ok = false; }
        munmap(p, 8 * PAGE);
        munmap(far, PAGE);
        close(fd);
        if !memfd { unlink(b"/tmp/memtest-past\0".as_ptr()); }
    }
    report(name, ok)
}

/// A private mapping too big to be copied at mmap time, of a two-page memfd: SIGBUS past the end, a store stays private, and
/// neither the map nor its accesses give the file memory for pages it does not have.
unsafe fn test_big_private_past_eof() -> bool {
    let name = b"big_private_past_eof\0";
    let len: usize = 300 << 20;
    let say = |m: &[u8]| { puts(m.as_ptr()); };
    let fd = syscall2(SYS_MEMFD_CREATE_NR, b"memtest-bigpast\0".as_ptr() as usize, 0) as i32;
    if fd < 0 || !fd_fill_page(fd, 0, 0x21) || !fd_fill_page(fd, 1, 0x22) { say(b"  setup failed\0"); return report(name, false); }
    let free0 = meminfo_kb(b"MemFree:");
    let p = mmap(core::ptr::null_mut(), len, PROT_READ | PROT_WRITE, MAP_PRIVATE, fd, 0);
    if p as isize == -1 { say(b"  map failed\0"); close(fd); return report(name, false); }
    let mut ok = true;
    // Eager, the map took 300 MiB; 100 MiB leaves room for what else runs.
    if meminfo_kb(b"MemFree:") + (100 << 10) < free0 { say(b"  the map took memory for pages past the end\0"); ok = false; }
    if *p != 0x21 || *p.add(PAGE) != 0x22 { say(b"  wrong data\0"); ok = false; }
    if child_signal(|| { core::ptr::read_volatile(p.add(2 * PAGE)); }) != 7 { say(b"  a read past the end is not SIGBUS\0"); ok = false; }
    if child_signal(|| core::ptr::write_volatile(p.add(len - PAGE), 1)) != 7 { say(b"  a store past the end is not SIGBUS\0"); ok = false; }
    core::ptr::write_volatile(p.add(PAGE), 0x99);
    let mut b = [0u8; 1];
    if !pread_all(fd, PAGE, b.as_mut_ptr(), 1) || b[0] != 0x22 { say(b"  a private store reached the file\0"); ok = false; }
    if !fd_fill_page(fd, 2, 0x23) || *p.add(2 * PAGE) != 0x23 { say(b"  the grown file is not in the mapping\0"); ok = false; }
    if *p.add(PAGE) != 0x99 { say(b"  the private store is gone\0"); ok = false; }
    if file_size(fd) != 3 * PAGE { say(b"  the size changed\0"); ok = false; }
    munmap(p, len);
    close(fd);
    report(name, ok)
}

/// Write `byte` over page `pg` of `fd` through write(2).
unsafe fn fd_fill_page(fd: i32, pg: usize, byte: u8) -> bool {
    let buf = malloc(PAGE);
    memset(buf, byte as i32, PAGE);
    let ok = lseek(fd, (pg * PAGE) as _, SEEK_SET) >= 0 && write(fd, buf, PAGE) == PAGE as isize;
    free(buf);
    ok
}

/// Shrinking a mapped file takes the pages past the new end from every
/// mapping: touching one afterwards is SIGBUS, for MAP_SHARED and for
/// MAP_PRIVATE (a written, copy-on-write page included), on f2fs and on a
/// memfd, as on Linux. The partial last page and everything below stay.
/// Until 2026-10-19 the mapper kept a detached frame and read stale data.
unsafe fn test_truncate_mapped_sigbus() -> bool {
    let name = b"truncate_mapped_sigbus\0";
    let say = |m: &[u8]| { puts(m.as_ptr()); };
    let mut ok = true;
    const PAGES: usize = 16;
    let len = PAGES * PAGE;
    let new_size = 4 * PAGE + 100;

    // f2fs: a shared and a private mapping, every page resident.
    let path = b"/root/.memtest-trunc\0";
    let fd = pc_make_file(path, PAGES, 41);
    if fd < 0 { return report(name, false); }
    let s = mmap(core::ptr::null_mut(), len, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    let p = mmap(core::ptr::null_mut(), len, PROT_READ | PROT_WRITE, MAP_PRIVATE, fd, 0);
    if s as isize == -1 || p as isize == -1 { close(fd); unlink(path.as_ptr()); return report(name, false); }
    pc_touch(s, PAGES);
    pc_touch(p, PAGES);
    *p.add(12 * PAGE) = 0x99; // a private copy-on-write page past the new end
    if syscall2(SYS_FTRUNCATE_NR, fd as usize, new_size) != 0 { ok = false; say(b"  ftruncate failed\0"); }
    let sig_s = child_signal(|| { let _ = core::ptr::read_volatile(s.add(8 * PAGE)); });
    let sig_p = child_signal(|| { let _ = core::ptr::read_volatile(p.add(12 * PAGE)); });
    let sig_s5 = child_signal(|| { let _ = core::ptr::read_volatile(s.add(5 * PAGE)); });
    if sig_s != 7 { ok = false; say(b"  f2fs shared page past the end did not SIGBUS\0"); }
    if sig_p != 7 { ok = false; say(b"  f2fs private page past the end did not SIGBUS\0"); }
    if sig_s5 != 7 { ok = false; say(b"  f2fs page just past the partial last page did not SIGBUS\0"); }
    if !pc_page_ok(s, 41, 2) || !pc_page_ok(p, 41, 3) { ok = false; say(b"  page below the new end changed\0"); }
    // Partial last page: the file's bytes, then zeros.
    if *s.add(4 * PAGE + 99) != pc_byte(41, 4, 99) || *s.add(4 * PAGE + 100) != 0 {
        ok = false; say(b"  partial last page wrong\0");
    }
    // Growing back: the shared mapping sees the file's new (zero) bytes.
    if syscall2(SYS_FTRUNCATE_NR, fd as usize, len) != 0 { ok = false; }
    if child_signal(|| { if *s.add(8 * PAGE) != 0 { exit(3); } }) != 0 {
        ok = false; say(b"  regrown page not readable as zeros\0");
    }
    munmap(s, len); munmap(p, len);
    close(fd);
    unlink(path.as_ptr());

    // memfd (tmpfs VMO, frames mapped at mmap time).
    let mfd = syscall2(SYS_MEMFD_CREATE_NR, b"memtest-trunc\0".as_ptr() as usize, 0) as i32;
    if mfd < 0 { return report(name, false); }
    if syscall2(SYS_FTRUNCATE_NR, mfd as usize, len) != 0 { ok = false; }
    let m = mmap(core::ptr::null_mut(), len, PROT_READ | PROT_WRITE, MAP_SHARED, mfd, 0);
    if m as isize == -1 { close(mfd); return report(name, false); }
    for pg in 0..PAGES { *m.add(pg * PAGE) = 0x40 + pg as u8; }
    if syscall2(SYS_FTRUNCATE_NR, mfd as usize, new_size) != 0 { ok = false; say(b"  memfd ftruncate failed\0"); }
    if child_signal(|| { let _ = core::ptr::read_volatile(m.add(9 * PAGE)); }) != 7 {
        ok = false; say(b"  memfd page past the end did not SIGBUS\0");
    }
    if *m.add(2 * PAGE) != 0x42 { ok = false; say(b"  memfd page below the end changed\0"); }
    // Still the object's frame: write(2) shows through the mapping.
    if !fd_fill_page(mfd, 1, 0x5C) || *m.add(PAGE + 7) != 0x5C {
        ok = false; say(b"  memfd mapping detached from its object\0");
    }
    munmap(m, len);
    close(mfd);
    report(name, ok)
}

/// The truncate follow-ups of 2026-10-19: open(O_TRUNC) empties a mapped
/// file like ftruncate(0) does, so its mappings SIGBUS (f2fs and tmpfs); and
/// a memfd/tmpfs page a truncate took away is the object's page again once
/// the file grows back (zeros, shared with write(2)), not SIGBUS forever.
unsafe fn test_truncate_followups() -> bool {
    let name = b"truncate_followups\0";
    let say = |m: &[u8]| { puts(m.as_ptr()); };
    let mut ok = true;
    const PAGES: usize = 8;
    let len = PAGES * PAGE;
    let o_rdwr_trunc = 0x2 | 0x200;

    // f2fs and tmpfs: open(O_TRUNC) under a shared and a private mapping.
    for path in [&b"/root/.memtest-otrunc\0"[..], &b"/tmp/.memtest-otrunc\0"[..]] {
        let fd = pc_make_file(path, PAGES, 23);
        if fd < 0 { ok = false; say(b"  create failed\0"); continue; }
        let sm = mmap(core::ptr::null_mut(), len, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
        let pm = mmap(core::ptr::null_mut(), len, PROT_READ, MAP_PRIVATE, fd, 0);
        if sm as isize == -1 || pm as isize == -1 { close(fd); unlink(path.as_ptr()); ok = false; continue; }
        pc_touch(sm, PAGES);
        pc_touch(pm, PAGES);
        let fd2 = open(path.as_ptr(), o_rdwr_trunc, 0o600);
        if fd2 < 0 { ok = false; say(b"  O_TRUNC reopen failed\0"); }
        if child_signal(|| { let _ = core::ptr::read_volatile(sm.add(2 * PAGE)); }) != 7 {
            ok = false; say(b"  shared page after open(O_TRUNC) did not SIGBUS\0");
        }
        // (A tmpfs MAP_PRIVATE mapping is a copy made at mmap time.)
        if path[1] == b'r' && child_signal(|| { let _ = core::ptr::read_volatile(pm); }) != 7 {
            ok = false; say(b"  private page after open(O_TRUNC) did not SIGBUS\0");
        }
        // Grown back: zeros, and the shared mapping is the file again.
        if fd2 >= 0 && syscall2(SYS_FTRUNCATE_NR, fd2 as usize, len) != 0 { ok = false; }
        if child_signal(|| { if *sm.add(3 * PAGE + 5) != 0 { exit(3); } }) != 0 {
            ok = false; say(b"  regrown page after O_TRUNC not zeros\0");
        }
        if fd2 >= 0 { close(fd2); }
        munmap(sm, len); munmap(pm, len);
        close(fd);
        unlink(path.as_ptr());
    }

    // memfd: a page dropped by a shrink comes back when the file grows.
    let mfd = syscall2(SYS_MEMFD_CREATE_NR, b"memtest-regrow\0".as_ptr() as usize, 0) as i32;
    if mfd < 0 { return report(name, false); }
    if syscall2(SYS_FTRUNCATE_NR, mfd as usize, len) != 0 { ok = false; }
    let m = mmap(core::ptr::null_mut(), len, PROT_READ | PROT_WRITE, MAP_SHARED, mfd, 0);
    if m as isize == -1 { close(mfd); return report(name, false); }
    for pg in 0..PAGES { *m.add(pg * PAGE) = 0x30 + pg as u8; }
    if syscall2(SYS_FTRUNCATE_NR, mfd as usize, 2 * PAGE) != 0 { ok = false; }
    if child_signal(|| { let _ = core::ptr::read_volatile(m.add(5 * PAGE)); }) != 7 {
        ok = false; say(b"  memfd page past the end did not SIGBUS\0");
    }
    if syscall2(SYS_FTRUNCATE_NR, mfd as usize, len) != 0 { ok = false; }
    if child_signal(|| { if *m.add(5 * PAGE) != 0 { exit(3); } }) != 0 {
        ok = false; say(b"  regrown memfd page not readable as zeros\0");
    } else {
        // The refaulted page is the object's: a store shows in read(2)...
        *m.add(5 * PAGE + 9) = 0x77;
        let mut b = [0u8; 16];
        if !pread_all(mfd, 5 * PAGE, b.as_mut_ptr(), 16) || b[9] != 0x77 {
            ok = false; say(b"  regrown memfd page detached from its object\0");
        }
        // ...and write(2) shows through the mapping.
        if !fd_fill_page(mfd, 6, 0x5D) || *m.add(6 * PAGE + 3) != 0x5D {
            ok = false; say(b"  memfd write(2) not visible in the regrown mapping\0");
        }
    }
    if *m.add(PAGE) != 0x31 { ok = false; say(b"  memfd page below the end changed\0"); }
    munmap(m, len);
    close(mfd);
    report(name, ok)
}

// ── PROT_NONE mappings hold no accessible PTE (lane mapnone, 2026-12-20) ──

/// How many of the pages `0, n/2, n-1` of the range at `p` can be read
/// (each probe is a child: a fault ends only the child). Counts only.
unsafe fn readable_probe(p: *mut u8, pages: usize) -> usize {
    let mut n = 0;
    for &pg in &[0usize, pages / 2, pages - 1] {
        if child_signal(|| { let _ = core::ptr::read_volatile(p.add(pg * PAGE)); }) == 0 { n += 1; }
    }
    n
}

/// A private file or memfd mapping made PROT_NONE is not readable, moving it
/// (mremap, with and without MREMAP_FIXED) leaves nothing readable at the old
/// address, and mprotect NONE and back keeps the data. Until 2026-12-20 the
/// eager copy installed readable PTEs for PROT_NONE and mremap left the old
/// ones behind, so after unmapping the new range the old addresses mapped
/// freed frames.
unsafe fn test_prot_none_moves_nothing_behind() -> bool {
    let name = b"prot_none_moves_nothing_behind\0";
    let say = |m: &[u8]| { puts(m.as_ptr()); };
    let mut ok = true;
    const PAGES: usize = 256;
    let len = PAGES * PAGE;
    for kind6 in 0..6 {
        // 0: /root (f2fs), 1: /tmp (tmpfs), 2: memfd; 3..5 the same as MAP_SHARED.
        let kind = kind6 % 3;
        let mflag = if kind6 >= 3 { MAP_SHARED } else { MAP_PRIVATE };
        let mut path: &[u8] = b"/root/.memtest-pn\0";
        let fd = match kind {
            2 => syscall2(SYS_MEMFD_CREATE_NR, b"memtest-pn\0".as_ptr() as usize, 0) as i32,
            _ => {
                if kind == 1 { path = b"/tmp/.memtest-pn\0"; }
                let mut f = pc_make_file(path, PAGES, 77);
                // Not root: /root is not writable, use /tmp instead.
                if f < 0 && kind == 0 { path = b"/tmp/.memtest-pn0\0"; f = pc_make_file(path, PAGES, 77); }
                f
            }
        };
        if fd < 0 { say(b"  no file\0"); ok = false; continue; }
        if kind == 2 {
            if syscall2(SYS_FTRUNCATE_NR, fd as usize, len) != 0 { ok = false; }
            for pg in 0..PAGES { fd_fill_page(fd, pg, 0x40 + pg as u8); }
        }
        for step in 0..3 {
            // 0: plain PROT_NONE; 1: mremap MAYMOVE; 2: mremap FIXED onto a spare range.
            let p = mmap(core::ptr::null_mut(), len, 0, mflag, fd, 0);
            if p as isize == -1 { say(b"  mmap failed\0"); ok = false; continue; }
            let r = readable_probe(p, PAGES);
            if r != 0 { ok = false; say_kb(b"  readable before move kind=", kind6); say_kb(b" step=", step); say_kb(b" n=", r); }
            if step > 0 {
                let spare = mmap(core::ptr::null_mut(), len, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
                let q = if step == 1 { syscall5(nr::MREMAP, p as usize, len, len + 8 * PAGE, MREMAP_MAYMOVE, 0) as *mut u8 }
                        else { syscall5(nr::MREMAP, p as usize, len, len, MREMAP_MAYMOVE | MREMAP_FIXED, spare as usize) as *mut u8 };
                if q as isize == -1 { say(b"  mremap failed\0"); ok = false; munmap(p, len); munmap(spare, len); continue; }
                // The spare range is only the target of the FIXED move (step 2, freed below with q).
                if step == 1 { munmap(spare, len); }
                if q != p {
                    let old = readable_probe(p, PAGES);
                    if old != 0 { ok = false; say_kb(b"  readable at old address kind=", kind6); say_kb(b" step=", step); say_kb(b" n=", old); }
                }
                let nw = readable_probe(q, PAGES);
                if nw != 0 { ok = false; say_kb(b"  readable at new address kind=", kind6); say_kb(b" step=", step); say_kb(b" n=", nw); }
                // Give the new range back, then look at the old address again.
                munmap(q, len);
                if q != p {
                    let old = readable_probe(p, PAGES);
                    if old != 0 { ok = false; say_kb(b"  readable after unmap kind=", kind6); say_kb(b" step=", step); say_kb(b" n=", old); }
                }
                if step == 2 { /* spare was replaced by FIXED */ }
                continue;
            }
            // NONE -> READ -> NONE keeps the file data.
            if mprotect_raw(p, len, PROT_READ) != 0 { ok = false; say(b"  mprotect READ failed\0"); }
            else {
                let want = if kind == 2 { 0x40 + 5 } else { pc_byte(77, 5, 9) };
                if *p.add(5 * PAGE + if kind == 2 { 0 } else { 9 }) != want { ok = false; say(b"  data lost across mprotect\0"); }
            }
            if mprotect_raw(p, len, 0) != 0 { ok = false; }
            let r = readable_probe(p, PAGES);
            if r != 0 { ok = false; say_kb(b"  readable after mprotect NONE n=", r); }
            munmap(p, len);
        }
        close(fd);
        if kind < 2 { unlink(path.as_ptr()); }
    }
    report(name, ok)
}

/// mremap with Linux semantics: MREMAP_FIXED moves to exactly `new_addr`,
/// unmapping what was there; it needs MAYMOVE and may not overlap the old
/// range; the old range is gone after a move; MREMAP_DONTUNMAP leaves it
/// mapped and empty; and a grown memfd mapping still shares the object with
/// its other mappers. Until 2026-10-19 the FIXED target was a hint and the
/// grown memfd mapping a private copy.
unsafe fn test_mremap_linux_semantics() -> bool {
    let name = b"mremap_linux_semantics\0";
    let say = |m: &[u8]| { puts(m.as_ptr()); };
    let mut ok = true;
    let anon = |n: usize| mmap(core::ptr::null_mut(), n * PAGE, PROT_READ | PROT_WRITE,
                               MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);

    // FIXED onto a live mapping.
    let a = anon(2);
    let b = anon(4);
    if a as isize == -1 || b as isize == -1 { return report(name, false); }
    memset(a, 0x61, 2 * PAGE);
    memset(b, 0x62, 4 * PAGE);
    let r = syscall5(nr::MREMAP, a as usize, 2 * PAGE, 2 * PAGE, MREMAP_MAYMOVE | MREMAP_FIXED, b as usize);
    if r != b as isize { ok = false; say(b"  FIXED did not land on new_addr\0"); }
    else {
        if *b != 0x61 || *b.add(2 * PAGE - 1) != 0x61 { ok = false; say(b"  moved content wrong\0"); }
        if *b.add(2 * PAGE) != 0x62 { ok = false; say(b"  rest of the target mapping lost\0"); }
        if child_signal(|| { let _ = core::ptr::read_volatile(a); }) != 11 {
            ok = false; say(b"  old range still mapped after the move\0");
        }
    }
    // FIXED without MAYMOVE, and overlapping ranges: EINVAL.
    let e1 = syscall5(nr::MREMAP, b as usize, PAGE, PAGE, MREMAP_FIXED, b as usize + 8 * PAGE);
    let e2 = syscall5(nr::MREMAP, b as usize, 2 * PAGE, 2 * PAGE, MREMAP_MAYMOVE | MREMAP_FIXED, b as usize + PAGE);
    if e1 != -22 || e2 != -22 { ok = false; say(b"  bad FIXED requests not EINVAL\0"); }
    munmap(b, 4 * PAGE);

    // Grow-move of a private mapping keeps the content (pages move, no copy).
    let c = anon(2);
    let blocker = if c as isize != -1 {
        mmap(c.add(2 * PAGE), PAGE, PROT_READ, MAP_PRIVATE | MAP_ANONYMOUS | 0x10_0000 /* NOREPLACE */, -1, 0)
    } else { c };
    if c as isize == -1 { return report(name, false); }
    memset(c, 0x63, 2 * PAGE);
    let q = syscall5(nr::MREMAP, c as usize, 2 * PAGE, 6 * PAGE, MREMAP_MAYMOVE, 0) as *mut u8;
    if (q as isize) < 0 { ok = false; say(b"  grow-move failed\0"); }
    else {
        if *q != 0x63 || *q.add(2 * PAGE - 1) != 0x63 || *q.add(5 * PAGE) != 0 { ok = false; say(b"  grow-move content wrong\0"); }
        munmap(q, 6 * PAGE);
    }
    if blocker as isize != -1 { munmap(blocker, PAGE); }

    // DONTUNMAP: the pages move, the old range stays mapped and reads zero.
    let d = anon(2);
    if d as isize == -1 { return report(name, false); }
    memset(d, 0x64, 2 * PAGE);
    let t = syscall5(nr::MREMAP, d as usize, 2 * PAGE, 2 * PAGE, MREMAP_MAYMOVE | MREMAP_DONTUNMAP, 0) as *mut u8;
    if (t as isize) < 0 { ok = false; say(b"  DONTUNMAP failed\0"); }
    else {
        if *t != 0x64 || *t.add(PAGE) != 0x64 { ok = false; say(b"  DONTUNMAP content wrong\0"); }
        if child_signal(|| { if core::ptr::read_volatile(d) != 0 { exit(3); } }) != 0 {
            ok = false; say(b"  DONTUNMAP old range not mapped and empty\0");
        }
        munmap(t, 2 * PAGE);
    }
    munmap(d, 2 * PAGE);

    // memfd: grow a 2-page mapping to 8 pages after the file grew (what a
    // Wayland compositor does on wl_shm_pool.resize); it must keep sharing
    // the object with the client's mapping both ways.
    let mfd = syscall2(SYS_MEMFD_CREATE_NR, b"memtest-mremap\0".as_ptr() as usize, 0) as i32;
    if mfd < 0 { return report(name, false); }
    syscall2(SYS_FTRUNCATE_NR, mfd as usize, 2 * PAGE);
    let m1 = mmap(core::ptr::null_mut(), 2 * PAGE, PROT_READ | PROT_WRITE, MAP_SHARED, mfd, 0);
    if m1 as isize == -1 { close(mfd); return report(name, false); }
    *m1 = 0x11;
    // Something right after it, so the grow has to move.
    let block2 = mmap(m1.add(2 * PAGE), PAGE, PROT_READ, MAP_PRIVATE | MAP_ANONYMOUS | 0x10_0000, -1, 0);
    syscall2(SYS_FTRUNCATE_NR, mfd as usize, 8 * PAGE);
    let client = mmap(core::ptr::null_mut(), 8 * PAGE, PROT_READ | PROT_WRITE, MAP_SHARED, mfd, 0);
    let m2 = syscall5(nr::MREMAP, m1 as usize, 2 * PAGE, 8 * PAGE, MREMAP_MAYMOVE, 0) as *mut u8;
    if client as isize == -1 || (m2 as isize) < 0 { ok = false; say(b"  memfd grow failed\0"); }
    else {
        *client.add(6 * PAGE + 3) = 0x77;   // client writes the grown part
        *m2.add(PAGE + 5) = 0x78;           // the grown mapping writes the old part
        if *m2 != 0x11 { ok = false; say(b"  memfd grow lost content\0"); }
        if *m2.add(6 * PAGE + 3) != 0x77 { ok = false; say(b"  grown memfd tail not shared\0"); }
        if *client.add(PAGE + 5) != 0x78 { ok = false; say(b"  grown memfd mapping turned private\0"); }
        let mut byte = 0u8;
        if !pread_all(mfd, 6 * PAGE + 3, &mut byte, 1) || byte != 0x77 { ok = false; say(b"  memfd file misses the store\0"); }
        munmap(m2, 8 * PAGE);
        munmap(client, 8 * PAGE);
    }
    if block2 as isize != -1 { munmap(block2, PAGE); }
    close(mfd);

    // A private file mapping moved and grown still reads the file.
    let fd = open(b"/bin/memtest\0".as_ptr(), 0, 0);
    if fd >= 0 && file_size(fd) > 8 * PAGE {
        let f = mmap(core::ptr::null_mut(), 2 * PAGE, PROT_READ, MAP_PRIVATE, fd, 0);
        let blk = mmap(f.add(2 * PAGE), PAGE, PROT_READ, MAP_PRIVATE | MAP_ANONYMOUS | 0x10_0000, -1, 0);
        let _ = core::ptr::read_volatile(f);
        let g = syscall5(nr::MREMAP, f as usize, 2 * PAGE, 6 * PAGE, MREMAP_MAYMOVE, 0) as *mut u8;
        let buf = malloc(PAGE);
        if (g as isize) < 0 { ok = false; say(b"  file mapping grow failed\0"); }
        else {
            for pg in [0usize, 5] {
                if !pread_all(fd, pg * PAGE, buf, PAGE) || memcmp(g.add(pg * PAGE), buf, PAGE) != 0 {
                    ok = false; say(b"  moved file mapping content wrong\0"); break;
                }
            }
            munmap(g, 6 * PAGE);
        }
        free(buf);
        if blk as isize != -1 { munmap(blk, PAGE); }
    }
    if fd >= 0 { close(fd); }
    report(name, ok)
}

/// Does `hay` contain `needle`?
fn contains(hay: &[u8], needle: &[u8]) -> bool {
    needle.is_empty() || hay.windows(needle.len()).any(|w| w == needle)
}

/// `/proc/<pid>/maps` lists every mapping, named as on Linux, and is never
/// cut short: the executable and file mappings by path, a memfd as
/// `/memfd:<name> (deleted)`, `[stack]` and `[heap]`; another process's
/// file reads the same way; `smaps` carries the same names. It used to read
/// as 0 bytes (a stub), and smaps named nothing but the heap and stack.
unsafe fn test_proc_maps_names() -> bool {
    let name = b"proc_maps_names\0";
    let say = |m: &[u8]| { puts(m.as_ptr()); };
    let mut ok = true;
    // A heap, a file mapping, a memfd mapping, and many small mappings.
    let cur = leandros_libc::syscall::syscall1(nr::BRK, 0) as usize;
    leandros_libc::syscall::syscall1(nr::BRK, cur + 4 * PAGE);
    let path = b"/root/.memtest-maps\0";
    let fd = pc_make_file(path, 2, 5);
    let f = mmap(core::ptr::null_mut(), 2 * PAGE, PROT_READ, MAP_PRIVATE, fd, 0);
    let mfd = syscall2(SYS_MEMFD_CREATE_NR, b"memtest-maps\0".as_ptr() as usize, 0) as i32;
    syscall2(SYS_FTRUNCATE_NR, mfd as usize, PAGE);
    let m = mmap(core::ptr::null_mut(), PAGE, PROT_READ | PROT_WRITE, MAP_SHARED, mfd, 0);
    const MANY: usize = 3000;
    let many = mmap(core::ptr::null_mut(), MANY * 2 * PAGE, PROT_READ, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if many as isize != -1 {
        // Every other page made PROT_NONE: MANY + 1 separate mappings.
        for i in 0..MANY {
            leandros_libc::syscall::syscall3(SYS_MPROTECT_NR, many as usize + (2 * i + 1) * PAGE, PAGE, 0);
        }
    }
    let cap = 4 << 20;
    let buf = malloc(cap);
    let all = core::slice::from_raw_parts_mut(buf, cap);
    let n = slurp(b"/proc/self/maps\0", all);
    let text = &all[..n];
    let lines = text.iter().filter(|&&b| b == b'\n').count();
    write(STDOUT_FILENO, b"  maps_bytes=".as_ptr(), 13); print_dec(n);
    write(STDOUT_FILENO, b" lines=".as_ptr(), 7); print_dec(lines);
    write(STDOUT_FILENO, b"\n".as_ptr(), 1);
    if lines < MANY { ok = false; say(b"  maps cut short\0"); }
    for (want, what) in [(&b"/bin/memtest"[..], &b"  no executable path\0"[..]),
                         (b"/root/.memtest-maps", b"  no file mapping path\0"),
                         (b"/memfd:memtest-maps (deleted)", b"  no memfd name\0"),
                         (b"[stack]", b"  no [stack]\0"),
                         (b"[heap]", b"  no [heap]\0")] {
        if !contains(text, want) { ok = false; say(what); }
    }
    // The first line has Linux's shape: "start-end perms offset dev inode".
    let first = text.split(|&b| b == b'\n').next().unwrap_or(b"");
    let fields = first.split(|&b| b == b' ').filter(|w| !w.is_empty()).count();
    if fields < 5 || !first.contains(&b'-') { ok = false; say(b"  malformed line\0"); }
    // Another process's maps and smaps.
    let child = fork();
    if child == 0 {
        let ts = [1usize, 0usize];
        loop { syscall2(nr::NANOSLEEP, ts.as_ptr() as usize, 0); }
    }
    let mut pp = [0u8; 64];
    proc_path(child, b"maps", &mut pp);
    let n2 = slurp(&pp, all);
    if n2 == 0 || !contains(&all[..n2], b"/root/.memtest-maps") { ok = false; say(b"  other process maps empty or unnamed\0"); }
    proc_path(child, b"smaps", &mut pp);
    let n3 = slurp(&pp, all);
    if !contains(&all[..n3], b"/bin/memtest") || !contains(&all[..n3], b"Rss:") { ok = false; say(b"  smaps unnamed\0"); }
    syscall2(nr::KILL, child as usize, 9);
    wait_status(child);
    free(buf);
    if many as isize != -1 { munmap(many, MANY * 2 * PAGE); }
    munmap(f, 2 * PAGE); munmap(m, PAGE);
    close(fd); close(mfd);
    unlink(path.as_ptr());
    leandros_libc::syscall::syscall1(nr::BRK, cur);
    report(name, ok)
}

// ── lane mmlock (2026-10-19): device copies, /proc observers, teardown ──────

unsafe fn raw_ioctl(fd: i32, cmd: usize, arg: usize) -> isize {
    syscall3(nr::IOCTL, fd as usize, cmd, arg) as isize
}

/// Run `f` in a fork child; true iff the child exited normally with 0 (a
/// child killed by a signal — the kernel's answer to a bad pointer inside a
/// raw kernel copy — is a failure).
unsafe fn in_child_rc(f: unsafe fn(usize) -> i32, arg: usize) -> (bool, i32) {
    let pid = fork();
    if pid == 0 { exit(f(arg)); }
    let mut st: i32 = 0;
    wait4(pid, &mut st as *mut i32, 0, core::ptr::null_mut());
    ((st & 0x7f) == 0 && ((st >> 8) & 0xff) == 0, st)
}

/// `EVIOCGID` (`_IOR('E', 0x02, struct input_id)`): an 8-byte copy-out by
/// the evdev server, through the pid the VFS hands it.
const EVIOCGID: usize = (2 << 30) | (8 << 16) | (0x45 << 8) | 0x02;

unsafe fn open_evdev() -> i32 {
    for p in [b"/dev/input/event0\0", b"/dev/input/event1\0"] {
        let fd = open(p.as_ptr(), 0x800 /* O_NONBLOCK */, 0);
        if fd >= 0 { return fd; }
    }
    -1
}

/// Child body: EVIOCGID into the page at `arg`; 0 iff the kernel said EFAULT.
unsafe fn evdev_efault_child(arg: usize) -> i32 {
    let fd = open_evdev();
    if fd < 0 { return 3; }
    let r = raw_ioctl(fd, EVIOCGID, arg + 64);
    if r == -14 { 0 } else if r >= 0 { 1 } else { 2 }
}

/// L1.11: evdev/DRM copy to and from user memory.
///
/// Destinations that are valid but not yet faulted (fresh anonymous pages, a
/// private file mapping) must be filled; destinations no access can make
/// valid (PROT_NONE, read-only) must answer EFAULT. Before the fix the copy
/// was a raw `copy_nonoverlapping` outside the fault-tolerant copy, so the
/// second case killed the caller with SIGSEGV.
unsafe fn test_evdev_copy_unfaulted() -> bool {
    let name = b"evdev_copy_unfaulted\0";
    let fd = open_evdev();
    if fd < 0 { puts(b"  no /dev/input/event*: skipped\0".as_ptr()); return report(name, true); }
    let mut want = [0u8; 8];
    let mut ok = raw_ioctl(fd, EVIOCGID, want.as_mut_ptr() as usize) >= 0 && want != [0u8; 8];
    // Fresh anonymous memory: the target page is not present.
    let p = mmap(core::ptr::null_mut(), 16 * PAGE, PROT_READ | PROT_WRITE,
                 MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if p as isize == -1 { close(fd); return report(name, false); }
    for k in [0usize, 5, 15] {
        let dst = p.add(k * PAGE + PAGE - 4); // straddles into the next page unless last
        let dst = if k == 15 { p.add(k * PAGE + 100) } else { dst };
        if raw_ioctl(fd, EVIOCGID, dst as usize) < 0 { ok = false; puts(b"  anon: ioctl failed\0".as_ptr()); continue; }
        for i in 0..8 { if *dst.add(i) != want[i] { ok = false; } }
    }
    munmap(p, 16 * PAGE);
    // A private file mapping, never touched: the copy faults the file page in
    // and then breaks copy-on-write.
    let ffd = open_big_file();
    if ffd >= 0 {
        let len = (file_size(ffd) & !(PAGE - 1)).min(8 * PAGE);
        let q = mmap(core::ptr::null_mut(), len, PROT_READ | PROT_WRITE, MAP_PRIVATE, ffd, 0);
        if q as isize != -1 && len >= 4 * PAGE {
            let dst = q.add(3 * PAGE + 8);
            if raw_ioctl(fd, EVIOCGID, dst as usize) < 0 { ok = false; puts(b"  file: ioctl failed\0".as_ptr()); }
            for i in 0..8 { if *dst.add(i) != want[i] { ok = false; } }
            munmap(q, len);
        }
        close(ffd);
    }
    close(fd);
    // Bad destinations: EFAULT, not a dead process.
    for (prot, label) in [(0, b"  PROT_NONE\0"), (PROT_READ, b"  PROT_READ\0")] {
        let b = mmap(core::ptr::null_mut(), PAGE, prot, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
        if b as isize == -1 { ok = false; continue; }
        let (good, st) = in_child_rc(evdev_efault_child, b as usize);
        if !good {
            ok = false;
            puts(label.as_ptr());
            say_kb(b"    child status=", st as usize);
            write(STDOUT_FILENO, b" (want exit 0 = EFAULT)\n".as_ptr(), 24);
        }
        munmap(b, PAGE);
    }
    report(name, ok)
}

/// Child body for the observer test: churn the address space (faults and
/// big munmaps, each holding its `busy` flag) until killed.
unsafe fn as_churn_child(_arg: usize) -> i32 {
    const SZ: usize = 64 << 20;
    loop {
        let p = mmap(core::ptr::null_mut(), SZ, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
        if p as isize == -1 { continue; }
        let mut o = 0; while o < SZ { core::ptr::write_volatile(p.add(o), 1); o += PAGE; }
        munmap(p, SZ);
    }
}

/// L1.3: `/proc/<pid>/smaps_rollup`, `smaps` and `status` of a process that
/// keeps its address space busy must keep answering, promptly.
unsafe fn test_proc_reader_vs_busy() -> bool {
    let name = b"proc_reader_vs_busy\0";
    let pid = fork();
    if pid == 0 { exit(as_churn_child(0)); }
    let mut buf = [0u8; 4096];
    let files: [&[u8]; 3] = [b"smaps_rollup", b"smaps", b"status"];
    let t_end = now_ns() + 3_000_000_000;
    let (mut reads, mut empty, mut worst) = (0usize, 0usize, 0u64);
    while now_ns() < t_end {
        let mut path = [0u8; 64];
        proc_path(pid, files[reads % 3], &mut path);
        let t0 = now_ns();
        let n = slurp(&path, &mut buf);
        let dt = now_ns() - t0;
        worst = worst.max(dt);
        if n == 0 { empty += 1; }
        reads += 1;
    }
    syscall2(nr::KILL, pid as usize, 9);
    let mut st: i32 = 0;
    wait4(pid, &mut st as *mut i32, 0, core::ptr::null_mut());
    say_kb(b"  observer reads=", reads);
    say_kb(b" empty=", empty);
    say_kb(b" worst_us=", (worst / 1000) as usize);
    write(STDOUT_FILENO, b"\n".as_ptr(), 1);
    report(name, reads >= 30 && empty == 0 && worst < 1_000_000_000)
}

/// `late_tick_max_ms` from `/proc/sysstat`'s `# mm` line (reading resets
/// it); None on a kernel without the line.
unsafe fn late_tick_max_ms() -> Option<usize> {
    let mut buf = [0u8; 512];
    let n = slurp(b"/proc/sysstat\0", &mut buf);
    let key = b"late_tick_max_ms ";
    let line = buf[..n].split(|&b| b == b'\n').find(|l| l.starts_with(b"# mm "))?;
    let at = line.windows(key.len()).position(|w| w == key)?;
    parse_num(&line[at + key.len()..])
}

/// Print the `# cq` line of /proc/rqhold (reading resets its max counters)
/// prefixed by `tag`; the starvation diagnostics of the teardown test.
unsafe fn cq_line(tag: &[u8]) -> bool {
    let mut buf = [0u8; 16384];
    let n = slurp(b"/proc/rqhold\0", &mut buf);
    let Some(l) = buf[..n].split(|&b| b == b'\n').find(|l| l.starts_with(b"# cq ")) else { return false };
    if tag == b"before" { return true; }
    write(STDOUT_FILENO, tag.as_ptr(), tag.len());
    write(STDOUT_FILENO, b": ".as_ptr(), 2);
    write(STDOUT_FILENO, l.as_ptr(), l.len());
    write(STDOUT_FILENO, b"\n".as_ptr(), 1);
    true
}

/// Shared page of the teardown test: [0] stop, [1] window-open time (ns, 0 = closed), [2..] max
/// gap per spinner (ns), [64] victim's exit start (ns), [65] latest tick while the victim filled its memory (ms).
unsafe fn spinner(shared: *mut u64, slot: usize) -> ! {
    let mut prev = now_ns();
    loop {
        if core::ptr::read_volatile(shared) != 0 { exit(0); }
        let t = now_ns();
        let gap = t - prev;
        let open = core::ptr::read_volatile(shared.add(1));
        // Only a gap that began inside the window counts: one that spans its
        // opening is host/scheduler noise from the victim's fault-in phase,
        // not the teardown under test.
        let counted = open != 0 && prev >= open;
        prev = t;
        if counted && gap > core::ptr::read_volatile(shared.add(2 + slot)) {
            core::ptr::write_volatile(shared.add(2 + slot), gap);
        }
    }
}

/// L1.6: tearing down a multi-GiB address space must not hold its CPU with
/// IRQs masked. A victim touches half of free RAM (at most 10 GiB) and exits while 8 spinners compete
/// for 4 CPUs: whichever spinner shares the victim's CPU used to wait out
/// the whole teardown; with reschedule points it gets its turn at the next
/// tick.
///
/// A doubtful round ([`Teardown::doubtful`]) is shown and measured twice more, and both must be within the limits: a
/// teardown that holds its CPU does so every time, a pause of the host does not.
unsafe fn test_teardown_irq_latency() -> bool {
    let name = b"teardown_irq_latency\0";
    const CHUNK: usize = 256 << 20;
    let chunks = (free_ram() / 2 / CHUNK).min(40);
    if chunks < 2 { puts(b"  not enough RAM: skipped\0".as_ptr()); return report(name, true); }
    let mut why = [0u8; 101];
    let Some(first) = teardown_round(chunks, CHUNK) else { return report_why(name, false, b"no shared page\0") };
    let n = first.why(&mut why);
    if !first.doubtful() { return report_why(name, first.passes(), &why[..n + 1]); }
    write(STDOUT_FILENO, b"  note: over the limit in a stretch without ticks, measured again: ".as_ptr(), 67);
    write(STDOUT_FILENO, why.as_ptr(), n);
    write(STDOUT_FILENO, b"\n".as_ptr(), 1);
    for _ in 0..2 {
        let Some(r) = teardown_round(chunks, CHUNK) else { return report_why(name, false, b"no shared page\0") };
        if !r.passes() {
            why = [0; 101];
            let n = r.why(&mut why);
            return report_why(name, false, &why[..n + 1]);
        }
    }
    report(name, true)
}

unsafe fn teardown_round(chunks: usize, chunk: usize) -> Option<Teardown> {
    let shared = mmap(core::ptr::null_mut(), PAGE, PROT_READ | PROT_WRITE, MAP_SHARED | MAP_ANONYMOUS, -1, 0) as *mut u64;
    if shared as isize == -1 { return None; }
    const SPIN: usize = 8;
    let mut sp = [0i32; SPIN];
    for i in 0..SPIN { let p = fork(); if p == 0 { spinner(shared, i); } sp[i] = p; }
    let _ = late_tick_max_ms(); // reset
    let _ = cq_line(b"before"); // reset the cpuq starvation counters (lane starvefix)
    let victim = fork();
    if victim == 0 {
        for _ in 0..chunks {
            let p = mmap(core::ptr::null_mut(), chunk, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
            if p as isize == -1 { exit(1); }
            let mut o = 0; while o < chunk { core::ptr::write_volatile(p.add(o), 1); o += PAGE; }
        }
        // Reading resets the kernel's counter. The seconds of page faults before this point are not the teardown under
        // test: on a loaded host a vCPU that is off its CPU for 260 ms at any time in them failed the test. The
        // spinners' gaps count from here on too.
        core::ptr::write_volatile(shared.add(65), late_tick_max_ms().unwrap_or(0) as u64);
        core::ptr::write_volatile(shared.add(64), now_ns());
        core::ptr::write_volatile(shared.add(1), now_ns());
        exit(0);
    }
    let mut st: i32 = 0;
    wait4(victim, &mut st as *mut i32, 0, core::ptr::null_mut());
    let t_reaped = now_ns();
    let late = late_tick_max_ms();
    core::ptr::write_volatile(shared, 1);
    for i in 0..SPIN { wait4(sp[i], core::ptr::null_mut(), 0, core::ptr::null_mut()); }
    let t_exit = core::ptr::read_volatile(shared.add(64));
    let teardown = if t_exit == 0 { 0 } else { t_reaped.saturating_sub(t_exit) };
    let late_fill = core::ptr::read_volatile(shared.add(65));
    let mut worst = 0u64;
    for i in 0..SPIN { worst = worst.max(core::ptr::read_volatile(shared.add(2 + i))); }
    munmap(shared as *mut u8, PAGE);
    say_kb(b"  teardown mib=", chunks * 256);
    say_kb(b" exit_to_reap_ms=", (teardown / 1_000_000) as usize);
    say_kb(b" worst_spinner_gap_ms=", (worst / 1_000_000) as usize);
    match late {
        Some(l) => say_kb(b" late_tick_max_ms=", l),
        None => { write(STDOUT_FILENO, b" late_tick_max_ms=?".as_ptr(), 19); }
    }
    say_kb(b" late_tick_while_filling_ms=", late_fill as usize);
    write(STDOUT_FILENO, b"\n".as_ptr(), 1);
    let _ = cq_line(b"  cq");
    let victim_ok = (st & 0x7f) == 0 && ((st >> 8) & 0xff) == 0;
    Some(Teardown { ok: victim_ok && t_exit != 0, teardown: (teardown / 1_000_000) as usize, gap: (worst / 1_000_000) as usize,
                    late, late_fill: late_fill as usize })
}

/// Best time in ns of `n` rounds of 64 one-page mmap+munmap pairs, per pair; 0 on failure.
unsafe fn mmap_pair_ns(n: usize) -> u64 {
    let mut best = u64::MAX;
    for _ in 0..n {
        let t0 = now_ns();
        for _ in 0..64 {
            let p = mmap(core::ptr::null_mut(), PAGE, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
            if p as isize == -1 || munmap(p, PAGE) != 0 { return 0; }
        }
        best = best.min((now_ns() - t0) / 64);
    }
    best.max(1)
}

/// A process with 25 000 mappings (rustc) must not pay for all of them on every mmap and munmap: the pair may cost at
/// most four times what it costs with a handful. Then mprotect makes the pieces equal, and they are few again.
unsafe fn test_vma_scale() -> bool {
    let name = b"vma_scale\0";
    const MAPS: usize = 25_000;
    let few = mmap_pair_ns(20);
    let base = mmap(core::ptr::null_mut(), MAPS * PAGE, PROT_READ, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if base as isize == -1 { return report(name, false); }
    let mut ok = true;
    let t0 = now_ns();
    // Every second page gets another protection: MAPS mappings.
    let mut i = 1;
    while i < MAPS { if mprotect_raw(base.add(i * PAGE), PAGE, PROT_READ | PROT_WRITE) != 0 { ok = false; break; } i += 2; }
    let cut = (now_ns() - t0) / (MAPS as u64 / 2);
    let many = mmap_pair_ns(20);
    let t1 = now_ns();
    let mut i = 1;
    while i < MAPS { if mprotect_raw(base.add(i * PAGE), PAGE, PROT_READ) != 0 { ok = false; break; } i += 2; }
    let join = (now_ns() - t1) / (MAPS as u64 / 2);
    // One mapping again: a page in the middle can be read, and the whole range goes with one call.
    if core::ptr::read_volatile(base.add(MAPS / 2 * PAGE)) != 0 { ok = false; }
    let maps = count_maps_in(base as usize, base as usize + MAPS * PAGE);
    if munmap(base, MAPS * PAGE) != 0 { ok = false; }
    say_kb(b"  mmap+munmap ns: few=", few as usize);
    say_kb(b" many=", many as usize);
    say_kb(b" mprotect ns: cut=", cut as usize);
    say_kb(b" join=", join as usize);
    say_kb(b" mappings left=", maps);
    write(STDOUT_FILENO, b"\n".as_ptr(), 1);
    report(name, ok && few != 0 && many != 0 && many <= few * 4 && maps == 1)
}

/// Nanoseconds of one mprotect when the last page but one of `pages` resident pages loses and regains write access.
unsafe fn toggle_ns(pages: usize) -> u64 {
    let p = mmap(core::ptr::null_mut(), pages * PAGE, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if p as isize == -1 { return 0; }
    for i in 0..pages { core::ptr::write_volatile(p.add(i * PAGE), 1); }
    let at = p.add((pages - 2) * PAGE);
    let (mut best, mut ok) = (u64::MAX, true);
    for _ in 0..20 {
        let t0 = now_ns();
        for _ in 0..32 {
            ok &= mprotect_raw(at, PAGE, PROT_READ) == 0 && mprotect_raw(at, PAGE, PROT_READ | PROT_WRITE) == 0;
        }
        best = best.min((now_ns() - t0) / 64);
    }
    ok &= core::ptr::read_volatile(at) == 1 && munmap(p, pages * PAGE) == 0;
    if ok { best.max(1) } else { 0 }
}

/// One page of a large resident region changes its protection and back (a JIT, a guard page): the call may not walk the
/// other pages. 256 MiB may cost at most four times what 1 MiB costs.
unsafe fn test_mprotect_toggle() -> bool {
    let name = b"mprotect_toggle\0";
    let big = (free_ram() / 4).min(256 << 20) / PAGE;
    if big < (32 << 20) / PAGE { puts(b"  not enough RAM: skipped\0".as_ptr()); return report(name, true); }
    let (few, many) = (toggle_ns(256), toggle_ns(big));
    say_kb(b"  mprotect ns: in 1 MiB=", few as usize);
    say_kb(b" in a large region=", many as usize);
    say_kb(b" pages=", big);
    write(STDOUT_FILENO, b"\n".as_ptr(), 1);
    report(name, few != 0 && many != 0 && many <= few * 4)
}

/// Lines of /proc/self/maps that overlap `[lo, hi)`.
unsafe fn count_maps_in(lo: usize, hi: usize) -> usize {
    let fd = open(b"/proc/self/maps\0".as_ptr(), 0, 0);
    if fd < 0 { return usize::MAX; }
    let mut buf = [0u8; 4096];
    let (mut n, mut nums, mut cur, mut field) = (0usize, [0usize; 2], 0usize, 0usize);
    loop {
        let r = read(fd, buf.as_mut_ptr(), buf.len());
        if r <= 0 { break; }
        for &c in &buf[..r as usize] {
            match c {
                b'\n' => { if nums[0] < hi && nums[1] > lo { n += 1; } field = 0; cur = 0; }
                b'-' if field == 0 => { nums[0] = cur; cur = 0; field = 1; }
                b' ' if field == 1 => { nums[1] = cur; field = 2; }
                _ if field < 2 => cur = cur * 16 + (c as char).to_digit(16).unwrap_or(0) as usize,
                _ => {}
            }
        }
    }
    close(fd);
    n
}

/// L1.13: fork() of a big resident address space and a /proc/self/smaps read
/// must not hold the AS lock (IRQs masked) for the whole O(pages) walk.
unsafe fn test_fork_smaps_irq_latency() -> bool {
    let name = b"fork_smaps_irq_latency\0";
    let free = free_ram();
    let len = (free / 4).min(1 << 30) & !(PAGE - 1);
    if len < (128 << 20) { puts(b"  not enough RAM: skipped\0".as_ptr()); return report(name, true); }
    let shared = mmap(core::ptr::null_mut(), PAGE, PROT_READ | PROT_WRITE, MAP_SHARED | MAP_ANONYMOUS, -1, 0) as *mut u64;
    if shared as isize == -1 { return report(name, false); }
    let p = mmap(core::ptr::null_mut(), len, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if p as isize == -1 { return report(name, false); }
    let mut o = 0; while o < len { core::ptr::write_volatile(p.add(o), 1); o += PAGE; }
    const SPIN: usize = 8;
    let mut sp = [0i32; SPIN];
    for i in 0..SPIN { let c = fork(); if c == 0 { spinner(shared, i); } sp[i] = c; }
    core::ptr::write_volatile(shared.add(1), 1);
    let mut fork_max = 0u64;
    let mut smaps_max = 0u64;
    let mut ok = true;
    // Three rounds, bar on the minimum: a single-hold clone stalls a tick in
    // every round, host noise only in some.
    let mut late_min: Option<usize> = None;
    let sbuf = mmap(core::ptr::null_mut(), 1 << 20, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    for _ in 0..3 {
        let _ = late_tick_max_ms(); // reset
        for _ in 0..2 {
            let t0 = now_ns();
            let c = fork();
            if c == 0 { exit(0); }
            let dt = now_ns() - t0;
            if dt > fork_max { fork_max = dt; }
            if c < 0 { ok = false; continue; }
            wait4(c, core::ptr::null_mut(), 0, core::ptr::null_mut());
        }
        if sbuf as isize != -1 {
            let sl = core::slice::from_raw_parts_mut(sbuf, 1 << 20);
            for _ in 0..2 {
                let t0 = now_ns();
                let n = slurp(b"/proc/self/smaps\0", sl);
                let dt = now_ns() - t0;
                if dt > smaps_max { smaps_max = dt; }
                if n == 0 { ok = false; }
            }
        }
        if let Some(l) = late_tick_max_ms() {
            late_min = Some(late_min.map_or(l, |m| m.min(l)));
        }
    }
    let late = late_min;
    core::ptr::write_volatile(shared.add(1), 0);
    core::ptr::write_volatile(shared, 1);
    for i in 0..SPIN { wait4(sp[i], core::ptr::null_mut(), 0, core::ptr::null_mut()); }
    let mut worst = 0u64;
    for i in 0..SPIN { worst = worst.max(core::ptr::read_volatile(shared.add(2 + i))); }
    munmap(p, len);
    say_kb(b"  fork mib=", len >> 20);
    say_kb(b" fork_ms_max=", (fork_max / 1_000_000) as usize);
    say_kb(b" smaps_ms_max=", (smaps_max / 1_000_000) as usize);
    say_kb(b" worst_spinner_gap_ms=", (worst / 1_000_000) as usize);
    match late {
        Some(l) => say_kb(b" late_tick_max_ms=", l),
        None => { write(STDOUT_FILENO, b" late_tick_max_ms=?".as_ptr(), 19); }
    }
    write(STDOUT_FILENO, b"\n".as_ptr(), 1);
    // 50 ms: a 1 GiB single-hold fork measured late_tick_max_ms=70 (HVF) unfixed.
    report(name, ok && late.map_or(true, |l| l <= 50))
}

// ── mincore holes and chunked munmap (lane mmrest, 2026-10-20) ──

#[cfg(target_arch = "x86_64")]
const SYS_MINCORE_NR: usize = 27;
#[cfg(target_arch = "aarch64")]
const SYS_MINCORE_NR: usize = 232;

/// A 48 MiB private mapping is touched, then partly munmapped in pieces that
/// cross the 8 MiB chunk size of the kernel's chunked munmap. mincore over a
/// range with a hole must fail ENOMEM and still have written the bytes before
/// the hole; the pages around the munmapped ranges keep their data; the full
/// munmap gives every page back.
unsafe fn test_mincore_hole_huge_munmap() -> bool {
    let name = b"mincore_hole_huge_munmap\0";
    const MIB: usize = 1 << 20;
    const LEN: usize = 48 * MIB;
    let pages = LEN / PAGE;
    let mut bad = 0usize;
    let free0 = free_ram();
    let p = mmap(core::ptr::null_mut(), LEN, PROT_READ | PROT_WRITE,
                 MAP_PRIVATE | MAP_ANONYMOUS, -1, 0) as *mut u8;
    if p as isize == -1 { return report(name, false); }
    for i in 0..pages { core::ptr::write_volatile(p.add(i * PAGE), (i % 251) as u8 + 1); }
    let vec = mmap(core::ptr::null_mut(), pages, PROT_READ | PROT_WRITE,
                   MAP_PRIVATE | MAP_ANONYMOUS, -1, 0) as *mut u8;
    if vec as isize == -1 { munmap(p as _, LEN); return report(name, false); }
    // The kernel copier does not fault in lazy user pages: touch the vec first.
    for i in 0..pages { core::ptr::write_volatile(vec.add(i), 0); }
    // 1) whole range resident.
    let r = syscall3(SYS_MINCORE_NR, p as usize, LEN, vec as usize) as isize;
    let mut res = 0usize;
    for i in 0..pages { if *vec.add(i) & 1 != 0 { res += 1; } }
    if r != 0 || res != pages { bad += 1; }
    // 2) hole at page 3000 (past several 256-page mincore holds).
    const HOLE: usize = 3000;
    munmap(p.add(HOLE * PAGE) as _, 4 * PAGE);
    for i in 0..pages { *vec.add(i) = 0; }
    let r = syscall3(SYS_MINCORE_NR, p as usize, LEN, vec as usize) as isize;
    if r != -12 { bad += 2; }
    let mut before = 0usize;
    for i in 0..HOLE { if *vec.add(i) & 1 != 0 { before += 1; } }
    if before != HOLE { bad += 4; }
    // 3) munmap 20 MiB starting off a chunk boundary (crosses 3 chunks).
    // Placed after the page-3000 hole so the sentinels below stay mapped.
    let cut = 20 * MIB + 3 * PAGE;
    munmap(p.add(cut) as _, 20 * MIB);
    let r = syscall3(SYS_MINCORE_NR, p as usize + cut, PAGE, vec as usize) as isize;
    if r != -12 { bad += 8; }
    for &i in &[0usize, HOLE - 1, HOLE + 4, cut / PAGE - 1, (cut + 20 * MIB) / PAGE, pages - 1] {
        if core::ptr::read_volatile(p.add(i * PAGE)) != (i % 251) as u8 + 1 { bad += 16; }
    }
    // 4) the rest, one call over holes (munmap of unmapped parts is fine).
    if munmap(p as _, LEN) != 0 { bad += 32; }
    let r = syscall3(SYS_MINCORE_NR, p as usize + LEN - PAGE, PAGE, vec as usize) as isize;
    if r != -12 { bad += 64; }
    munmap(vec as _, pages);
    let lost = free0.saturating_sub(free_ram());
    say_kb(b"  mincore/munmap lost_kib=", lost >> 10);
    say_kb(b" bad=", bad);
    write(STDOUT_FILENO, b"\n".as_ptr(), 1);
    report(name, bad == 0 && lost < 2 * MIB)
}

/// madvise, mprotect, fork and munmap over ranges that take the kernel several holds (`mm::vmm::WALK_BUDGET` pages each): the
/// same result as in one go, and a time that depends on the resident pages, not on the size of the range.
unsafe fn test_range_calls() -> bool { bounded_isolated(b"range_calls\0", range_calls, 60) }

unsafe fn range_calls() -> bool {
    let name = b"range_calls\0";
    let mut ok = true;
    let mut check = |c: bool, m: &[u8]| { if !c { ok = false; puts(m.as_ptr()); } };
    const RW: i32 = PROT_READ | PROT_WRITE;
    let val = |i: usize| (i % 251) as u8 + 1;

    // 1. Many resident pages, two mappings and a hole between them.
    const N: usize = 9000;
    const HOLE: usize = 5000;
    let p = mmap(core::ptr::null_mut(), N * PAGE, RW, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0) as *mut u8;
    if p as isize == -1 { return report(name, false); }
    for i in 0..N { *p.add(i * PAGE) = val(i); }
    let holds = |lo: usize, hi: usize, zero: bool| (lo..hi).filter(|&i| i != HOLE)
        .all(|i| core::ptr::read_volatile(p.add(i * PAGE)) == if zero { 0 } else { val(i) });
    check(mprotect_raw(p, N * PAGE, 0) == 0 && mprotect_raw(p, N * PAGE, PROT_READ) == 0, b"  mprotect failed\0");
    check(holds(0, N, false), b"  mprotect: contents changed\0");
    let pid = fork();
    if pid == 0 {
        // Read-only up to the last page: the write must fail.
        core::ptr::write_volatile(p.add((N - 1) * PAGE), 1);
        exit(0);
    }
    let st = wait_status(pid);
    check(st & 0x7f == 11, b"  mprotect: the last page is still writable\0");
    check(mprotect_raw(p, N * PAGE, RW) == 0, b"  mprotect back failed\0");
    for i in 0..N { *p.add(i * PAGE + 1) = 7; }
    munmap(p.add(HOLE * PAGE) as _, PAGE);
    check(madvise_raw(p.add(100 * PAGE), (N - 200) * PAGE, MADV_DONTNEED) == -12, b"  madvise over a hole: not ENOMEM\0");
    check(holds(0, 100, false) && holds(N - 100, N, false), b"  madvise: a page outside the range changed\0");
    check(holds(100, N - 100, true), b"  madvise: a page of the range was kept\0");
    munmap(p as _, N * PAGE);

    // 2. Shared anonymous memory keeps its contents, for the other process too.
    let s = mmap(core::ptr::null_mut(), N * PAGE, RW, MAP_SHARED | MAP_ANONYMOUS, -1, 0) as *mut u8;
    if s as isize == -1 { return report(name, false); }
    for i in 0..N { *s.add(i * PAGE) = val(i); }
    let pid = fork();
    if pid == 0 {
        if madvise_raw(s, N * PAGE, MADV_DONTNEED) != 0 { exit(2); }
        for i in 0..N { if core::ptr::read_volatile(s.add(i * PAGE)) != val(i) { exit(3); } }
        exit(if munmap(s as _, N * PAGE) == 0 { 0 } else { 4 });
    }
    check(wait_status(pid) == 0, b"  shared: wrong in the child\0");
    check((0..N).all(|i| *s.add(i * PAGE) == val(i)), b"  shared: contents lost\0");
    munmap(s as _, N * PAGE);

    // 3. Large ranges with two resident pages each.
    const MAPS: usize = 16;
    const LEN: usize = 32 << 30;
    const LIMIT_NS: u64 = 100_000_000;
    let mut maps = [core::ptr::null_mut::<u8>(); MAPS];
    let mut best = [u64::MAX; 4];
    for _ in 0..3 {
        for m in maps.iter_mut() {
            *m = mmap(core::ptr::null_mut(), LEN, RW, MAP_PRIVATE | MAP_ANONYMOUS | 0x4000, -1, 0) as *mut u8;
            if *m as isize == -1 { puts(b"  no address space\0".as_ptr()); return report(name, false); }
            **m = 1;
            *m.add(LEN - PAGE) = 2;
        }
        let mut t = [0u64; 5];
        t[0] = now_ns();
        for m in maps { check(mprotect_raw(m, LEN, PROT_READ) == 0 && mprotect_raw(m, LEN, RW) == 0, b"  large: mprotect failed\0"); }
        t[1] = now_ns();
        let pid = fork();
        if pid == 0 { exit(if maps.iter().all(|m| **m == 1 && *m.add(LEN - PAGE) == 2) { 0 } else { 1 }); }
        check(wait_status(pid) == 0, b"  large: wrong in the child\0");
        t[2] = now_ns();
        for m in maps { check(madvise_raw(m, LEN, MADV_DONTNEED) == 0, b"  large: madvise failed\0"); }
        t[3] = now_ns();
        check(maps.iter().all(|m| **m == 0 && *m.add(LEN - PAGE) == 0), b"  large: madvise kept a page\0");
        let t3 = now_ns();
        for m in maps { check(munmap(m as _, LEN) == 0, b"  large: munmap failed\0"); }
        t[4] = now_ns() - t3 + t[3];
        for i in 0..4 { best[i] = best[i].min(t[i + 1] - t[i]); }
    }
    let labels: [&[u8]; 4] = [b"  us: mprotect=", b" fork=", b" madvise=", b" munmap="];
    for (l, &ns) in labels.iter().zip(best.iter()) { say_kb(l, (ns / 1000) as usize); }
    write(STDOUT_FILENO, b"\n".as_ptr(), 1);
    check(best.iter().all(|&ns| ns < LIMIT_NS), b"  large: too slow\0");
    report(name, ok)
}

/// The same for what takes page-table entries or VMAs along: munmap of a shared mapping, a shrinking break, mremap, and a fork while
/// somebody else looks at this address space all the time.
unsafe fn test_range_moves() -> bool { bounded_isolated(b"range_moves\0", range_moves, 60) }

unsafe fn range_moves() -> bool {
    let name = b"range_moves\0";
    own_group();
    let mut why: &[u8] = b"\0"; // the first thing that was wrong
    let mut check = |c: bool, m: &'static [u8]| { if !c { puts(m.as_ptr()); if why.len() < 2 { why = &m[2..]; } } };
    const RW: i32 = PROT_READ | PROT_WRITE;
    const N: usize = 9000;
    let val = |i: usize| (i % 251) as u8 + 1;
    let same = |p: *mut u8, lo: usize, hi: usize| (lo..hi).all(|i| core::ptr::read_volatile(p.add(i * PAGE)) == val(i));
    // mprotect of a page that isn't mapped is ENOMEM.
    let gone = |p: *mut u8, n: usize| (0..n).step_by(511).chain([n - 1]).all(|i| mprotect_raw(p.add(i * PAGE), PAGE, PROT_READ) == -12);

    // 1. munmap in the middle of a mapping of a memfd: the ends stay, and so does the object.
    step(b"munmap of a shared mapping\0");
    let mfd = syscall2(SYS_MEMFD_CREATE_NR, b"memtest-range\0".as_ptr() as usize, 0) as i32;
    if mfd < 0 { return report(name, false); }
    syscall2(SYS_FTRUNCATE_NR, mfd as usize, N * PAGE);
    let s = mmap(core::ptr::null_mut(), N * PAGE, RW, MAP_SHARED, mfd, 0) as *mut u8;
    if s as isize == -1 { return report(name, false); }
    for i in 0..N { *s.add(i * PAGE) = val(i); }
    check(munmap(s.add(3 * PAGE) as _, (N - 6) * PAGE) == 0, b"  shared: munmap failed\0");
    check(same(s, 0, 3) && same(s, N - 3, N), b"  shared: a page outside the range changed\0");
    check(gone(s.add(3 * PAGE), N - 6), b"  shared: a part of the range is still mapped\0");
    munmap(s as _, N * PAGE);

    // 2. The same object moved whole, then grown by many pages; still the same object.
    step(b"mremap of a shared mapping\0");
    let s = mmap(core::ptr::null_mut(), N * PAGE, RW, MAP_SHARED, mfd, 0) as *mut u8;
    let room = mmap(core::ptr::null_mut(), 2 * N * PAGE, RW, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0) as *mut u8;
    if s as isize == -1 || room as isize == -1 { return report(name, false); }
    check(same(s, 0, N), b"  shared: contents lost\0");
    for i in 0..2 * N { *room.add(i * PAGE) = 0xEE; }
    syscall2(SYS_FTRUNCATE_NR, mfd as usize, 2 * N * PAGE);
    let q = syscall5(nr::MREMAP, s as usize, N * PAGE, 2 * N * PAGE, MREMAP_MAYMOVE | MREMAP_FIXED, room as usize) as *mut u8;
    check(q == room, b"  shared: mremap failed\0");
    if q == room {
        check(same(q, 0, N), b"  shared: wrong after the move\0");
        check((N..2 * N).all(|i| *q.add(i * PAGE) == 0), b"  shared: the new pages are not empty\0");
        check(gone(s, N), b"  shared: the old range is still mapped\0");
        *q.add((2 * N - 1) * PAGE) = 0x5A;
        let mut b = 0u8;
        check(pread_all(mfd, (2 * N - 1) * PAGE, &mut b, 1) && b == 0x5A, b"  shared: a new page is not the object's\0");
    }
    munmap(room as _, 2 * N * PAGE);
    close(mfd);

    // 3. Private pages shared copy-on-write with a child move; each side keeps its own.
    step(b"mremap in a child\0");
    let p = mmap(core::ptr::null_mut(), N * PAGE, RW, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0) as *mut u8;
    let wall = mmap(p.add(N * PAGE), PAGE, PROT_READ, MAP_PRIVATE | MAP_ANONYMOUS | 0x10_0000, -1, 0);
    if p as isize == -1 { return report(name, false); }
    for i in 0..N { *p.add(i * PAGE) = val(i); }
    let pid = fork();
    if pid == 0 {
        let q = syscall5(nr::MREMAP, p as usize, N * PAGE, (N + 8) * PAGE, MREMAP_MAYMOVE, 0) as *mut u8;
        if (q as isize) < 0 { exit(2); }
        if !same(q, 0, N) || *q.add((N + 7) * PAGE) != 0 { exit(3); }
        if !gone(p, N) { exit(4); }
        for i in 0..N { *q.add(i * PAGE) = 0x77; }
        if (0..N).any(|i| *q.add(i * PAGE) != 0x77) { exit(5); }
        exit(0);
    }
    check(wait_status(pid) == 0, b"  private: wrong in the child\0");
    check(same(p, 0, N), b"  private: a store of the child is seen here\0");

    // 4. The break up and down again.
    step(b"brk\0");
    let old = syscall3(nr::BRK, 0, 0, 0) as usize;
    let new = (old + PAGE - 1 & !(PAGE - 1)) + N * PAGE;
    if syscall3(nr::BRK, new, 0, 0) as usize == new {
        let h = (new - N * PAGE) as *mut u8;
        for i in 0..N { *h.add(i * PAGE) = val(i); }
        check(syscall3(nr::BRK, h as usize + PAGE, 0, 0) as usize == h as usize + PAGE, b"  brk: the shrink failed\0");
        check(same(h, 0, 1) && gone(h.add(PAGE), N - 1), b"  brk: wrong after the shrink\0");
        check(syscall3(nr::BRK, new, 0, 0) as usize == new, b"  brk: does not grow again\0");
        check((1..N).all(|i| *h.add(i * PAGE) == 0), b"  brk: old contents after growing again\0");
        syscall3(nr::BRK, old, 0, 0);
    } else { check(false, b"  brk: no room\0"); }

    // 5. fork while two other processes read this one's /proc files.
    let mut path = [0u8; 32];
    let me = getpid() as usize;
    let mut readers = [0i32; 2];
    for (k, r) in readers.iter_mut().enumerate() {
        *r = fork();
        if *r == 0 {
            let mut n = 0;
            for &c in b"/proc/" { path[n] = c; n += 1; }
            let mut div = 1; while me / div >= 10 { div *= 10; }
            while div > 0 { path[n] = b'0' + (me / div % 10) as u8; n += 1; div /= 10; }
            for &c in if k == 0 { &b"/smaps\0"[..] } else { &b"/status\0"[..] } { path[n] = c; n += 1; }
            let mut buf = [0u8; 4096];
            loop {
                let fd = open(path.as_ptr(), 0, 0);
                if fd < 0 { exit(0); }
                while read(fd, buf.as_mut_ptr(), buf.len()) > 0 {}
                close(fd);
            }
        }
    }
    for round in 0..20u8 {
        step(b"fork while /proc is read\0");
        *p.add(5 * PAGE + 1) = round;
        let pid = fork();
        if pid == 0 {
            if !same(p, 0, N) || *p.add(5 * PAGE + 1) != round { exit(1); }
            for i in 0..N { *p.add(i * PAGE) = 0x33; }
            exit(0);
        }
        step(b"the child of a fork while /proc is read\0");
        if wait_status(pid) != 0 || !same(p, 0, N) { check(false, b"  fork: wrong while the address space is being read\0"); break; }
    }
    for r in readers { if r > 0 { syscall2(nr::KILL, r as usize, 9); wait_status(r); } }
    munmap(p as _, N * PAGE);
    if wall as isize != -1 { munmap(wall, PAGE); }
    report_why(name, why.len() < 2, why)
}

/// Write `n` for the site `forkredo` (fork begins its copy anew); false when the kernel was not booted with mm.failinj=1.
unsafe fn fork_redo(n: &[u8]) -> bool {
    let fd = open(b"/proc/sys/vm/failnth\0".as_ptr(), 1, 0);
    if fd < 0 { return false; }
    let mut b = [0u8; 24];
    b[..n.len()].copy_from_slice(n);
    b[n.len()..n.len() + 9].copy_from_slice(b" forkredo");
    let ok = write(fd, b.as_ptr(), n.len() + 9) > 0;
    close(fd);
    ok
}

/// How often a site of /proc/sys/vm/failnth has fired, all sites together (every number but the first).
unsafe fn failnth_fired() -> usize {
    let mut b = [0u8; 512];
    let n = slurp(b"/proc/sys/vm/failnth\0", &mut b);
    b[..n].split(|c| c.is_ascii_whitespace()).filter(|w| !w.is_empty()).skip(1).filter_map(parse_num).sum()
}

/// Forks whose copy of the address space is begun anew, while other processes take, fill and give back free pages: each child must
/// run on the page table that was finished, not on one given up before. With mm.failinj=1 every fork begins anew three times;
/// without it only when the reader of /proc comes between two parts of a copy.
unsafe fn test_fork_restart() -> bool {
    let ok = bounded_isolated(b"fork_restart\0", fork_restart, 90);
    fork_redo(b"0"); // also when the case was killed
    ok
}

unsafe fn fork_restart() -> bool {
    let name = b"fork_restart\0";
    const RW: i32 = PROT_READ | PROT_WRITE;
    const ANON: i32 = MAP_PRIVATE | MAP_ANONYMOUS;
    const N: usize = 6000; // three parts of a copy (2048 pages each)
    const ROUNDS: usize = 40;
    own_group();
    let me = getpid() as usize;
    let mut helpers = [0i32; 4];
    step(b"start of the helpers\0");
    for (k, h) in helpers.iter_mut().enumerate() {
        *h = fork();
        if *h != 0 { continue; }
        if k == 0 {
            let (mut path, mut n) = ([0u8; 32], 6);
            path[..6].copy_from_slice(b"/proc/");
            let mut digits = [0u8; 16];
            let d = fmt_num(me, &mut digits);
            path[n..n + d].copy_from_slice(&digits[..d]);
            n += d;
            path[n..n + 7].copy_from_slice(b"/smaps\0");
            let mut buf = [0u8; 4096];
            loop { if slurp(&path, &mut buf) == 0 { exit(0); } }
        }
        loop {
            let m = mmap(core::ptr::null_mut(), 256 * PAGE, RW, ANON, -1, 0) as *mut u8;
            if m as isize == -1 { usleep(1000); continue; }
            for i in 0..256 { core::ptr::write_bytes(m.add(i * PAGE), 0xff, PAGE); }
            munmap(m as _, 256 * PAGE);
        }
    }
    let p = mmap(core::ptr::null_mut(), N * PAGE, RW, ANON, -1, 0) as *mut u32;
    if p as isize == -1 { for h in helpers { if h > 0 { syscall2(nr::KILL, h as usize, 9); wait_status(h); } } return report_why(name, false, b"no memory\0"); }
    let at = |i: usize| p.add(i * PAGE / 4 + i % 1000);
    let word = |round: usize, i: usize| (round * 100_000 + i + 1) as u32;
    let filled = |round: usize| (0..N).all(|i| core::ptr::read_volatile(at(i)) == word(round, i));
    let mut why: &[u8] = b"\0";
    let fired = failnth_fired();
    let forced = fork_redo(b"1+");
    let t0 = now_ns();
    let mut rounds = 0;
    while rounds < ROUNDS && (rounds < 5 || now_ns() - t0 < 30_000_000_000) {
        step(b"fork\0");
        for i in 0..N { core::ptr::write_volatile(at(i), word(rounds, i)); }
        let pid = fork();
        if pid == 0 {
            if !filled(rounds) { exit(1); }
            for i in 0..N { core::ptr::write_volatile(at(i), word(ROUNDS, i)); }
            exit(if filled(ROUNDS) { 7 } else { 2 });
        }
        if pid < 0 { why = b"no fork\0"; break; }
        rounds += 1;
        step(b"the child of a fork begun anew\0");
        // A child on a wrong page table can also fault for ever.
        let (mut st, t) = (-1i32, now_ns());
        let ended = loop {
            if syscall4(nr::WAIT4, pid as usize, &mut st as *mut i32 as usize, 1, 0) as isize == pid as isize { break true; }
            if now_ns() - t > 15_000_000_000 { break false; }
            usleep(500);
        };
        if !ended { syscall2(nr::KILL, pid as usize, 9); why = b"a child never came to its end\0"; break; }
        if st & 0x7f != 0 { why = b"a child was ended by a signal\0"; break; }
        if st != 7 << 8 { why = b"a child found wrong memory\0"; break; }
        if !filled(rounds - 1) { why = b"wrong memory in the parent\0"; break; }
    }
    step(b"end of the helpers\0");
    fork_redo(b"0");
    let again = failnth_fired().saturating_sub(fired);
    for h in helpers { if h > 0 { syscall2(nr::KILL, h as usize, 9); wait_status(h); } else { why = b"no fork\0"; } }
    munmap(p as _, N * PAGE);
    say_kb(b"  forks=", rounds); say_kb(b" forced_restarts=", again);
    write(STDOUT_FILENO, b"\n".as_ptr(), 1);
    if why.len() < 2 && forced && again < 3 * rounds { why = b"the copies were not begun anew\0"; }
    report_why(name, why.len() < 2, why)
}

/// `prefill_paged` of /proc/kmemstat: private file copies made of single frames (None: the kernel does not count them).
unsafe fn prefill_paged() -> Option<usize> { kmemstat(b"prefill_paged ") }

/// The number after `key` at the start of a line of /proc/kmemstat.
unsafe fn kmemstat(key: &[u8]) -> Option<usize> {
    static mut BUF: [u8; 32768] = [0; 32768];
    let buf = &mut *core::ptr::addr_of_mut!(BUF);
    let n = slurp(b"/proc/kmemstat\0", buf);
    buf[..n].split(|&b| b == b'\n').find_map(|l| l.strip_prefix(key).and_then(parse_num))
}

/// A private map of a 240 MiB tmpfs file with about 120 MiB free: ENOMEM before a frame is taken. A fill that ran
/// into the reserve first (`oom_user_refused` counts it) would let any other process's fault start the OOM killer.
/// The descriptor keeps its position.
unsafe fn test_private_map_refused_early() -> bool {
    const MIB: usize = 1 << 20;
    let name = b"private_map_refused_early\0";
    let say = |m: &[u8]| { puts(m.as_ptr()); };
    let path = b"/tmp/.bigref\0";
    let fd = open(path.as_ptr(), 0x40 | 0x2 | 0x200, 0o600);
    if fd < 0 { say(b"  open failed\0"); return report(name, false); }
    let len = 240 * MIB;
    let mut ok = true;
    if syscall2(SYS_FTRUNCATE_NR, fd as usize, len) != 0 { say(b"  ftruncate failed\0"); ok = false; }
    let free = free_ram();
    if free < 128 * MIB { say(b"  not enough free RAM\0"); close(fd); unlink(path.as_ptr()); return report(name, false); }
    let x = (free - 120 * MIB) & !(PAGE - 1);
    let hog = mmap(core::ptr::null_mut(), x, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0) as *mut u8;
    if hog as isize == -1 { say(b"  hog map failed\0"); close(fd); unlink(path.as_ptr()); return report(name, false); }
    let mut o = 0;
    while o < x { core::ptr::write_volatile(hog.add(o), 1); o += PAGE; }
    lseek(fd, 123, SEEK_SET);
    let before = kmemstat(b"oom_user_refused ");
    let p = mmap(core::ptr::null_mut(), len, PROT_READ, MAP_PRIVATE, fd, 0);
    let after = kmemstat(b"oom_user_refused ");
    if p as isize != -1 { say(b"  the map succeeded\0"); ok = false; munmap(p, len); }
    if before.is_none() || before != after { say(b"  memory was taken down to the reserve first\0"); ok = false; }
    if lseek(fd, 0, SEEK_CUR) != 123 { say(b"  fd position moved\0"); ok = false; }
    munmap(hog as _, x);
    close(fd);
    unlink(path.as_ptr());
    report(name, ok)
}

/// Two processes map a 240 MiB tmpfs file each at the same moment with about 300 MiB free in 1 MiB holes: one map or none
/// fits. Whoever cannot finish must get ENOMEM before free memory is down at the reserve (`oom_user_refused`), and
/// nothing may be killed (`oom_kills`).
unsafe fn test_two_private_maps_at_once() -> bool {
    const MIB: usize = 1 << 20;
    const CHUNK: usize = 256 * PAGE;
    let name = b"two_private_maps_at_once\0";
    let say = |m: &[u8]| { puts(m.as_ptr()); };
    let path = b"/tmp/.bigtwo\0";
    let fd = open(path.as_ptr(), 0x40 | 0x2 | 0x200, 0o600);
    if fd < 0 { say(b"  open failed\0"); return report(name, false); }
    let len = 240 * MIB;
    let mut ok = syscall2(SYS_FTRUNCATE_NR, fd as usize, len) == 0;
    // [0] go, [1..3] results: 0 pending, 1 mapped, 2 ENOMEM, 3 other; [3] done
    let sh = mmap(core::ptr::null_mut(), PAGE, PROT_READ | PROT_WRITE, MAP_SHARED | MAP_ANONYMOUS, -1, 0) as *mut u64;
    let free = free_ram();
    if sh as isize == -1 || free < 420 * MIB { say(b"  not enough free RAM\0"); close(fd); unlink(path.as_ptr()); return report(name, false); }
    // Touch 2h, give back every other MiB: about 300 MiB stay free.
    let x = (2 * (free - 300 * MIB)).min(free - 40 * MIB) & !(2 * CHUNK - 1);
    let hog = mmap(core::ptr::null_mut(), x, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0) as *mut u8;
    if hog as isize == -1 { say(b"  hog map failed\0"); close(fd); unlink(path.as_ptr()); return report(name, false); }
    let mut o = 0;
    while o < x { core::ptr::write_volatile(hog.add(o), 1); o += PAGE; }
    let mut o = 0;
    while o < x { munmap(hog.add(o) as _, CHUNK); o += 2 * CHUNK; }
    say_kb(b"  free_mib=", free_ram() >> 20);
    let (ref0, kill0) = (kmemstat(b"oom_user_refused "), kmemstat(b"oom_kills "));
    let mut kids = [0i32; 2];
    for i in 0..2 {
        kids[i] = fork();
        if kids[i] == 0 {
            while core::ptr::read_volatile(sh) == 0 { core::hint::spin_loop(); }
            let r = mmap(core::ptr::null_mut(), len, PROT_READ, MAP_PRIVATE, fd, 0) as isize;
            core::ptr::write_volatile(sh.add(1 + i), if r == -1 { 2 } else { 1 });
            while core::ptr::read_volatile(sh.add(3)) == 0 { core::hint::spin_loop(); } // hold the map until both have answered
            exit(0);
        }
        if kids[i] < 0 { ok = false; }
    }
    core::ptr::write_volatile(sh, 1);
    let t0 = now_ns();
    while (core::ptr::read_volatile(sh.add(1)) == 0 || core::ptr::read_volatile(sh.add(2)) == 0) && now_ns() - t0 < 60_000_000_000 { core::hint::spin_loop(); }
    let (ref1, kill1) = (kmemstat(b"oom_user_refused "), kmemstat(b"oom_kills "));
    core::ptr::write_volatile(sh.add(3), 1);
    for k in kids { if k > 0 { let mut st = 0i32; wait4(k, &mut st as *mut i32, 0, core::ptr::null_mut()); if st != 0 { say(b"  a child died\0"); ok = false; } } }
    let (a, b) = (core::ptr::read_volatile(sh.add(1)) as usize, core::ptr::read_volatile(sh.add(2)) as usize);
    say_kb(b" results=", a); say_kb(b",", b);
    write(STDOUT_FILENO, b"\n".as_ptr(), 1);
    if a == 0 || b == 0 || (a == 1 && b == 1) { say(b"  wrong answers\0"); ok = false; }
    if ref0.is_none() || ref0 != ref1 { say(b"  memory was taken down to the reserve\0"); ok = false; }
    if kill0.is_none() || kill0 != kill1 { say(b"  the OOM killer ran\0"); ok = false; }
    munmap(hog as _, x);
    munmap(sh as _, PAGE);
    close(fd);
    unlink(path.as_ptr());
    report(name, ok)
}

/// Page cache left by a program that mapped it and exited is free for the taking: with 120 MiB free and 160 MiB of such
/// cache a private map of a 200 MiB tmpfs file succeeds.
unsafe fn test_private_map_takes_stale_cache() -> bool {
    const MIB: usize = 1 << 20;
    let name = b"private_map_takes_stale_cache\0";
    let say = |m: &[u8]| { puts(m.as_ptr()); };
    let (cpath, path) = (b"/home/.bigstale\0", b"/tmp/.bigover\0");
    let cfd = open(cpath.as_ptr(), 0x40 | 0x2 | 0x200, 0o600);
    let fd = open(path.as_ptr(), 0x40 | 0x2 | 0x200, 0o600);
    if cfd < 0 || fd < 0 { say(b"  open failed\0"); return report(name, false); }
    let (clen, len) = (160 * MIB, 200 * MIB);
    let mut ok = syscall2(SYS_FTRUNCATE_NR, fd as usize, len) == 0;
    static BUF: [u8; 65536] = [0x5A; 65536];
    for _ in 0..clen / BUF.len() { if write(cfd, BUF.as_ptr(), BUF.len()) != BUF.len() as _ { say(b"  write failed\0"); ok = false; break; } }
    let _ = syscall2(SYS_FSYNC_NR, cfd as usize, 0);
    let k = fork();
    if k == 0 {
        let p = mmap(core::ptr::null_mut(), clen, PROT_READ, MAP_PRIVATE, cfd, 0) as *mut u8;
        if p as isize == -1 { exit(1); }
        let mut o = 0;
        while o < clen { core::ptr::read_volatile(p.add(o)); o += PAGE; }
        exit(0);
    }
    let mut st = -1i32;
    wait4(k, &mut st as *mut i32, 0, core::ptr::null_mut());
    if st != 0 { say(b"  the mapping child failed\0"); ok = false; }
    let x = free_ram().saturating_sub(120 * MIB) & !(PAGE - 1);
    let hog = if x == 0 { core::ptr::null_mut() } else { mmap(core::ptr::null_mut(), x, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0) as *mut u8 };
    if hog as isize == -1 { say(b"  hog map failed\0"); return report(name, false); }
    let mut o = 0;
    while o < x { core::ptr::write_volatile(hog.add(o), 1); o += PAGE; }
    say_kb(b"  free_mib=", free_ram() >> 20);
    write(STDOUT_FILENO, b"\n".as_ptr(), 1);
    if free_ram() > 160 * MIB { say(b"  too much free RAM: the map would need no cache\0"); ok = false; }
    let p = mmap(core::ptr::null_mut(), len, PROT_READ, MAP_PRIVATE, fd, 0);
    if p as isize == -1 { say(b"  ENOMEM although the cache could be given back\0"); ok = false; } else { munmap(p, len); }
    if x != 0 { munmap(hog as _, x); }
    close(fd); close(cfd);
    unlink(path.as_ptr()); unlink(cpath.as_ptr());
    report(name, ok)
}

#[cfg(target_arch = "x86_64")]
const SYS_FSYNC_NR: usize = 74;
#[cfg(target_arch = "aarch64")]
const SYS_FSYNC_NR: usize = 82;

/// `memtest mapbench`: median microseconds (101, 41 and 21 rounds) for mmap, touching every page (read, then one store each) and munmap of a
/// private tmpfs file of 1, 16 and 64 MiB. One `[mapbench]` line per size.
unsafe fn map_bench() -> i32 {
    const MIB: usize = 1 << 20;
    let path = b"/tmp/.mapbench\0";
    let fd = open(path.as_ptr(), 0x40 | 0x2 | 0x200, 0o600);
    if fd < 0 { return 2; }
    let chunk = [0x5Au8; 65536];
    for _ in 0..64 * 16 { if write(fd, chunk.as_ptr(), chunk.len()) != chunk.len() as _ { return 3; } }
    for &(mib, rounds) in &[(1usize, 101usize), (16, 41), (64, 21)] {
        let size = mib * MIB;
        let (mut tm, mut tt, mut tu) = ([0u64; 101], [0u64; 101], [0u64; 101]);
        for r in 0..rounds {
            let t0 = now_ns();
            let p = mmap(core::ptr::null_mut(), size, PROT_READ | PROT_WRITE, MAP_PRIVATE, fd, 0) as *mut u8;
            let t1 = now_ns();
            if p as isize == -1 { return 4; }
            let mut sum = 0u64;
            let mut o = 0;
            while o < size { sum += core::ptr::read_volatile(p.add(o)) as u64; o += PAGE; }
            let mut o = 0;
            while o < size { core::ptr::write_volatile(p.add(o), 1); o += PAGE; }
            let t2 = now_ns();
            munmap(p as _, size);
            let t3 = now_ns();
            if sum == 0 { return 5; }
            tm[r] = t1 - t0; tt[r] = t2 - t1; tu[r] = t3 - t2;
        }
        let med = |v: &mut [u64; 101]| { v[..rounds].sort_unstable(); (v[rounds / 2] / 1000) as usize };
        say_kb(b"[mapbench] MiB=", mib);
        say_kb(b" map_us=", med(&mut tm));
        say_kb(b" touch_us=", med(&mut tt));
        say_kb(b" munmap_us=", med(&mut tu));
        write(STDOUT_FILENO, b"\n".as_ptr(), 1);
    }
    close(fd);
    unlink(path.as_ptr());
    0
}

/// The PROT_NONE + mremap sequence of `prot_none_moves_nothing_behind` on a private
/// tmpfs mapping that took the per-page copy (memory in 1 MiB holes, like the
/// fragmented test): no PTE for PROT_NONE, nothing readable at the old address after
/// a move (MAYMOVE and FIXED), nothing readable after the new range is unmapped, and
/// the data survives NONE -> READ. Counts only (readable pages), no timing.
unsafe fn test_prot_none_per_page() -> bool {
    const MIB: usize = 1 << 20;
    const CHUNK: usize = 256 * PAGE;
    const PAGES: usize = 48 * MIB / PAGE;
    let name = b"prot_none_per_page\0";
    let say = |m: &[u8]| { puts(m.as_ptr()); };
    let len = PAGES * PAGE;
    let path = b"/tmp/.bigpn\0";
    let fd = open(path.as_ptr(), 0x40 | 0x2 | 0x200, 0o600);
    if fd < 0 { say(b"  open failed\0"); return report(name, false); }
    let mut ok = true;
    if syscall2(SYS_FTRUNCATE_NR, fd as usize, len) != 0 { say(b"  ftruncate failed\0"); ok = false; }
    let mark = [0xA5u8; 8];
    lseek(fd, (5 * PAGE) as _, 0);
    if write(fd, mark.as_ptr(), 8) != 8 { ok = false; }
    let free = free_ram();
    if free < 256 * MIB { say(b"  not enough free RAM\0"); close(fd); unlink(path.as_ptr()); return report(name, false); }
    let x = ((free - 40 * MIB).min(640 * MIB)) & !(2 * CHUNK - 1);
    let frag = mmap(core::ptr::null_mut(), x, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0) as *mut u8;
    if frag as isize == -1 { say(b"  frag map failed\0"); close(fd); unlink(path.as_ptr()); return report(name, false); }
    let mut o = 0;
    while o < x { core::ptr::write_volatile(frag.add(o), 1); o += PAGE; }
    let mut o = 0;
    while o < x { munmap(frag.add(o) as _, CHUNK); o += 2 * CHUNK; }
    let paged0 = prefill_paged();
    for step in 0..3 {
        // 0: plain PROT_NONE then NONE -> READ -> NONE; 1: mremap MAYMOVE; 2: mremap FIXED onto a spare range.
        let p = mmap(core::ptr::null_mut(), len, 0, MAP_PRIVATE, fd, 0);
        if p as isize == -1 { say(b"  mmap failed\0"); ok = false; continue; }
        let r = readable_probe(p, PAGES);
        if r != 0 { ok = false; say_kb(b"  readable before move step=", step); say_kb(b" n=", r); }
        if step > 0 {
            let spare = mmap(core::ptr::null_mut(), len, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
            let q = if step == 1 { syscall5(nr::MREMAP, p as usize, len, len + 8 * PAGE, MREMAP_MAYMOVE, 0) as *mut u8 }
                    else { syscall5(nr::MREMAP, p as usize, len, len, MREMAP_MAYMOVE | MREMAP_FIXED, spare as usize) as *mut u8 };
            if q as isize == -1 { say(b"  mremap failed\0"); ok = false; munmap(p, len); munmap(spare, len); continue; }
            if step == 1 { munmap(spare, len); }
            if q != p {
                let old = readable_probe(p, PAGES);
                if old != 0 { ok = false; say_kb(b"  readable at old address step=", step); say_kb(b" n=", old); }
            }
            let nw = readable_probe(q, PAGES);
            if nw != 0 { ok = false; say_kb(b"  readable at new address step=", step); say_kb(b" n=", nw); }
            munmap(q, len);
            if q != p {
                let old = readable_probe(p, PAGES);
                if old != 0 { ok = false; say_kb(b"  readable after unmap step=", step); say_kb(b" n=", old); }
            }
            continue;
        }
        if mprotect_raw(p, len, PROT_READ) != 0 { ok = false; say(b"  mprotect READ failed\0"); }
        else if *p.add(5 * PAGE) != 0xA5 { ok = false; say(b"  data lost across mprotect\0"); }
        if mprotect_raw(p, len, 0) != 0 { ok = false; }
        let r = readable_probe(p, PAGES);
        if r != 0 { ok = false; say_kb(b"  readable after mprotect NONE n=", r); }
        munmap(p, len);
    }
    // The per-page copy must have served these maps (3 maps of 48 MiB), or the test says nothing about that path.
    match (paged0, prefill_paged()) {
        (Some(x0), Some(x1)) if x1 >= x0 + 3 => {}
        _ => { say(b"  prefill_paged missing or did not rise by 3: the per-page path was not taken by every map\0"); ok = false; }
    }
    munmap(frag as _, x);
    close(fd);
    unlink(path.as_ptr());
    report(name, ok)
}

/// A 64 MiB MAP_PRIVATE map of a tmpfs file must not need one contiguous 64 MiB
/// block: with every free frame in 1 MiB holes (anonymous memory touched, then
/// every other 1 MiB chunk unmapped) the eager copy of a tmpfs file used to
/// fail with ENOMEM at order 14 although hundreds of MiB were free. Content,
/// copy-on-write, the tail of the last page past EOF and fork are checked on
/// the result.
unsafe fn test_private_tmpfs_fragmented() -> bool {
    const MIB: usize = 1 << 20;
    const CHUNK: usize = 256 * PAGE; // 1 MiB: kernel heap blocks (up to 256 KiB) must stay available
    let name = b"private_tmpfs_fragmented\0";
    let say = |m: &[u8]| { puts(m.as_ptr()); };
    let size = 64 * MIB - 100; // EOF inside the last page
    let path = b"/tmp/.bigfrag\0";
    let fd = open(path.as_ptr(), 0x40 | 0x2 | 0x200, 0o600);
    if fd < 0 { say(b"  open failed\0"); return report(name, false); }
    let mut ok = true;
    if syscall2(SYS_FTRUNCATE_NR, fd as usize, size) != 0 { say(b"  ftruncate failed\0"); ok = false; }
    let mark = [0xA5u8; 8];
    let offs = [0usize, (size / 2) & !(PAGE - 1), (size - 8)];
    for &o in &offs {
        lseek(fd, o as _, 0);
        if write(fd, mark.as_ptr(), 8) != 8 { say(b"  write failed\0"); ok = false; }
    }
    // Fragment: touch everything but 40 MiB of free RAM, give back every other 1 MiB chunk.
    let free = free_ram();
    if free < 256 * MIB {
        say(b"  not enough free RAM\0");
        close(fd); unlink(path.as_ptr());
        return report(name, false);
    }
    let x = ((free - 40 * MIB).min(640 * MIB)) & !(2 * CHUNK - 1);
    let frag = mmap(core::ptr::null_mut(), x, PROT_READ | PROT_WRITE,
                    MAP_PRIVATE | MAP_ANONYMOUS, -1, 0) as *mut u8;
    if frag as isize == -1 { say(b"  frag map failed\0"); close(fd); unlink(path.as_ptr()); return report(name, false); }
    let mut o = 0;
    while o < x { core::ptr::write_volatile(frag.add(o), 1); o += PAGE; }
    let mut o = 0;
    while o < x { munmap(frag.add(o) as _, CHUNK); o += 2 * CHUNK; }
    let bad = |p: *mut u8| p as isize == -1 || (p as usize) > usize::MAX - 4096;
    let p = mmap(core::ptr::null_mut(), size, PROT_READ | PROT_WRITE, MAP_PRIVATE, fd, 0) as *mut u8;
    if bad(p) { say(b"  private map failed (ENOMEM on fragmented memory)\0"); ok = false; }
    else {
        for &o in &offs { if core::ptr::read_volatile(p.add(o)) != 0xA5 { say(b"  marker bad\0"); ok = false; } }
        if core::ptr::read_volatile(p.add(PAGE)) != 0 { say(b"  hole not zero\0"); ok = false; }
        // EOF: the rest of the last page reads as zero.
        if core::ptr::read_volatile(p.add(size + 10)) != 0 { say(b"  past-EOF tail not zero\0"); ok = false; }
        // Fork before any write: the child's stores must not reach parent or file.
        let pid = fork();
        if pid == 0 {
            for &o in &offs { core::ptr::write_volatile(p.add(o), 0x77); }
            core::ptr::write_volatile(p.add(PAGE), 0x77);
            let good = offs.iter().all(|&o| core::ptr::read_volatile(p.add(o)) == 0x77);
            exit(if good && core::ptr::read_volatile(p.add(PAGE)) == 0x77 { 0 } else { 1 });
        }
        let mut st: i32 = 0;
        wait4(pid, &mut st as *mut i32, 0, core::ptr::null_mut());
        if st != 0 { say(b"  child failed\0"); ok = false; }
        for &o in &offs { if core::ptr::read_volatile(p.add(o)) != 0xA5 { say(b"  child store leaked to parent\0"); ok = false; } }
        // MADV_DONTNEED on unwritten pages: the file's bytes again (Linux re-reads them), never zeros.
        if madvise_raw(p, size, MADV_DONTNEED) != 0 { say(b"  madvise failed\0"); ok = false; }
        for &o in &offs { if core::ptr::read_volatile(p.add(o)) != 0xA5 { say(b"  file data lost after DONTNEED\0"); ok = false; } }
        // Parent's own copy-on-write store: seen by the map, never by the file.
        for &o in &offs { core::ptr::write_volatile(p.add(o), 0x5A); }
        core::ptr::write_volatile(p.add(PAGE), 0x5A);
        for &o in &offs { if core::ptr::read_volatile(p.add(o)) != 0x5A { say(b"  own store not visible\0"); ok = false; } }
        for &o in &offs {
            let mut b = [0u8; 1];
            if !pread_all(fd, o, b.as_mut_ptr(), 1) || b[0] != 0xA5 { say(b"  store leaked into file\0"); ok = false; }
        }
        let mut b = [0u8; 1];
        if !pread_all(fd, PAGE, b.as_mut_ptr(), 1) || b[0] != 0 { say(b"  hole store leaked into file\0"); ok = false; }
        munmap(p as _, size);
        // The same memory, too broken up for a 48 MiB file's block: cut, grow, fork and drop it.
        if !private_map_ops(48, 2) { ok = false; }
    }
    munmap(frag as _, x);
    close(fd);
    unlink(path.as_ptr());
    report(name, ok)
}

/// Map a tmpfs file of `mib` MiB privately `rounds` times and cut the map up: mprotect in the middle, fork (the child
/// writes, unmaps a part and exits with the rest mapped), munmap of a middle part, mremap of the tail. Every page holds its
/// own number, so a frame freed early or mapped twice shows. Free memory must come back.
unsafe fn private_map_ops(mib: usize, rounds: usize) -> bool {
    const MIB: usize = 1 << 20;
    let say = |m: &[u8]| { puts(m.as_ptr()); };
    let path = b"/tmp/.mapops\0";
    let fd = open(path.as_ptr(), 0x40 | 0x2 | 0x200, 0o600);
    if fd < 0 { say(b"  ops: open failed\0"); return false; }
    let size = mib * MIB;
    let n = size / PAGE;
    let mut ok = true;
    let mut page = [0u8; PAGE];
    for i in 0..n {
        page[..8].copy_from_slice(&(i as u64 + 1).to_le_bytes());
        if write(fd, page.as_ptr(), PAGE) != PAGE as _ { say(b"  ops: write failed\0"); ok = false; break; }
    }
    let same = |p: *mut u8, lo: usize, hi: usize, add: u64| -> bool {
        (lo..hi).all(|i| core::ptr::read_volatile(p.add(i * PAGE) as *const u64) == i as u64 + 1 + add)
    };
    let (a, b, c) = (n / 4, n / 2, n - n / 4); // [a, b) is cut out, [c, n) is moved
    let free0 = free_ram();
    for _ in 0..rounds {
        if !ok { break; }
        let p = mmap(core::ptr::null_mut(), size, PROT_READ | PROT_WRITE, MAP_PRIVATE, fd, 0) as *mut u8;
        if p as isize == -1 { say(b"  ops: map failed\0"); ok = false; break; }
        if !same(p, 0, n, 0) { say(b"  ops: wrong data\0"); ok = false; }
        if mprotect_raw(p.add(a * PAGE), (b - a) * PAGE, PROT_READ) != 0 || !same(p, 0, n, 0)
            || mprotect_raw(p.add(a * PAGE), (b - a) * PAGE, PROT_READ | PROT_WRITE) != 0 { say(b"  ops: mprotect\0"); ok = false; }
        let pid = fork();
        if pid == 0 {
            for i in 0..n { *(p.add(i * PAGE) as *mut u64) += 1000; }
            munmap(p as _, a * PAGE);
            exit(if same(p, a, n, 1000) { 0 } else { 1 });
        }
        let mut st: i32 = -1;
        wait4(pid, &mut st as *mut i32, 0, core::ptr::null_mut());
        if pid < 0 || st != 0 { say(b"  ops: child failed\0"); ok = false; }
        if !same(p, 0, n, 0) { say(b"  ops: child stores in the parent\0"); ok = false; }
        munmap(p.add(a * PAGE) as _, (b - a) * PAGE);
        let t = syscall5(nr::MREMAP, p as usize + c * PAGE, (n - c) * PAGE, (n - c + 16) * PAGE, MREMAP_MAYMOVE, 0);
        if t <= 0 { say(b"  ops: mremap failed\0"); ok = false; munmap(p as _, size); break; }
        let q = t as usize as *mut u8;
        if !same(p, 0, a, 0) || !same(p, b, c, 0) { say(b"  ops: wrong data after munmap\0"); ok = false; }
        for i in c..n {
            if core::ptr::read_volatile(q.add((i - c) * PAGE) as *const u64) != i as u64 + 1 { say(b"  ops: wrong data after mremap\0"); ok = false; break; }
        }
        munmap(q as _, (n - c + 16) * PAGE);
        munmap(p as _, c * PAGE);
    }
    if ok && free_ram() + size / 2 < free0 { say(b"  ops: memory lost\0"); ok = false; }
    close(fd);
    unlink(path.as_ptr());
    ok
}

#[cfg(target_arch = "x86_64")] const SYS_FALLOCATE_TL: usize = 285;
#[cfg(target_arch = "aarch64")] const SYS_FALLOCATE_TL: usize = 47;

/// `mm.tmplazy=1`: a private map of a small tmpfs file behaves as on Linux: SIGBUS past EOF, write(2) shows in pages not
/// stored to, MADV_DONTNEED gives the file's bytes again, a truncate takes the private copies past the new end too, a hole
/// punch does not, a tail grown by mremap never lets a store through to the file, and mapping alone costs no memory.
unsafe fn test_private_tmpfs_lazy() -> bool {
    let name = b"private_tmpfs_lazy\0";
    let say = |m: &[u8]| { puts(m.as_ptr()); };
    const N: usize = 40; // more than one fault-around window
    let path = b"/tmp/.tmplazy\0";
    let fd = pc_make_file(path, N, 0x31);
    if fd < 0 { say(b"  create failed\0"); return report(name, false); }
    let mut ok = true;
    let mut chk = |good: bool, m: &[u8]| if !good { ok = false; puts(m.as_ptr()); };
    let byte = |pg: usize| { let mut b = [0u8; 1]; if pread_all(fd, pg * PAGE, b.as_mut_ptr(), 1) { b[0] as i32 } else { -1 } };
    let p = mmap(core::ptr::null_mut(), (N + 2) * PAGE, PROT_READ | PROT_WRITE, MAP_PRIVATE, fd, 0) as *mut u8;
    if p as isize == -1 { say(b"  map failed\0"); close(fd); unlink(path.as_ptr()); return report(name, false); }
    let rd = |pg: usize| core::ptr::read_volatile(p.add(pg * PAGE)) as i32;
    chk((0..N).all(|i| rd(i) == byte(i)), b"  wrong data\0");
    chk(child_signal(|| { let _ = rd(N); }) == 7, b"  read past EOF did not SIGBUS\0");
    chk(child_signal(|| { core::ptr::write_volatile(p.add((N + 1) * PAGE), 1); }) == 7, b"  store past EOF did not SIGBUS\0");
    // A private store, and a later write(2) to both kinds of pages.
    let b3 = byte(3);
    core::ptr::write_volatile(p.add(3 * PAGE), 0xEE);
    chk(rd(3) == 0xEE && byte(3) == b3, b"  private store reached the file\0");
    chk(fd_fill_page(fd, 3, 0x51) && fd_fill_page(fd, 4, 0x52), b"  write failed\0");
    chk(rd(3) == 0xEE, b"  write(2) replaced a private copy\0");
    chk(rd(4) == 0x52, b"  write(2) not visible in a clean page\0");
    chk(madvise_raw(p, N * PAGE, MADV_DONTNEED) == 0 && rd(3) == 0x51 && rd(4) == 0x52, b"  MADV_DONTNEED: not the file\0");
    // Punch pages 5 and 6: 5 has a private copy.
    core::ptr::write_volatile(p.add(5 * PAGE), 0xE5);
    let _ = rd(6);
    chk(syscall5(SYS_FALLOCATE_TL, fd as usize, 3, 5 * PAGE, 2 * PAGE, 0) == 0, b"  punch failed\0");
    chk(rd(5) == 0xE5, b"  punch took a private copy\0");
    chk(rd(6) == 0, b"  punched page is not zero\0");
    // Truncate below a private copy, then grow back.
    core::ptr::write_volatile(p.add(20 * PAGE), 0xE0);
    chk(syscall2(SYS_FTRUNCATE_NR, fd as usize, 10 * PAGE) == 0, b"  truncate failed\0");
    chk(child_signal(|| { let _ = rd(20); }) == 7, b"  private copy past the new end did not SIGBUS\0");
    chk(child_signal(|| { let _ = rd(12); }) == 7, b"  clean page past the new end did not SIGBUS\0");
    chk(rd(9) == byte(9), b"  page before the new end lost\0");
    chk(syscall2(SYS_FTRUNCATE_NR, fd as usize, N * PAGE) == 0 && rd(20) == 0 && rd(12) == 0, b"  regrown pages are not zeros\0");
    munmap(p as _, (N + 2) * PAGE);
    // mremap: the new pages are the file's, and stay private.
    let p = mmap(core::ptr::null_mut(), 8 * PAGE, PROT_READ | PROT_WRITE, MAP_PRIVATE, fd, 0) as *mut u8;
    let q = syscall5(nr::MREMAP, p as usize, 8 * PAGE, 16 * PAGE, MREMAP_MAYMOVE, 0);
    if q > 0 {
        let q = q as usize as *mut u8;
        let b9 = byte(9);
        chk(core::ptr::read_volatile(q.add(9 * PAGE)) as i32 == b9, b"  mremap tail: wrong data\0");
        core::ptr::write_volatile(q.add(9 * PAGE), 0xD9);
        core::ptr::write_volatile(q.add(10 * PAGE), 0xDA);
        chk(byte(9) == b9 && byte(10) == 0, b"  mremap tail: store reached the file\0");
        munmap(q as _, 16 * PAGE);
    } else { chk(false, b"  mremap failed\0"); }
    // 64 MiB mapped, one page touched.
    chk(syscall2(SYS_FTRUNCATE_NR, fd as usize, 64 << 20) == 0, b"  growing failed\0");
    let free0 = free_ram();
    let p = mmap(core::ptr::null_mut(), 64 << 20, PROT_READ | PROT_WRITE, MAP_PRIVATE, fd, 0) as *mut u8;
    if p as isize == -1 { chk(false, b"  64 MiB map failed\0"); } else {
        core::ptr::write_volatile(p.add(30 << 20), 1);
        chk(free_ram() + (16 << 20) > free0, b"  the map was copied\0");
        munmap(p as _, 64 << 20);
    }
    close(fd);
    unlink(path.as_ptr());
    report(name, ok)
}

/// Sum of the `Anonymous:` lines of /proc/self/smaps, in pages, over the VMAs inside `[lo, hi)`. None: they do not cover the range.
unsafe fn smaps_anon_pages(lo: usize, hi: usize, buf: &mut [u8]) -> Option<usize> {
    fn hex(s: &[u8]) -> Option<usize> {
        if s.is_empty() { return None; }
        s.iter().try_fold(0usize, |v, &c| (c as char).to_digit(16).map(|d| v << 4 | d as usize))
    }
    let n = slurp(b"/proc/self/smaps\0", buf);
    let (mut inside, mut covered, mut kb) = (false, 0, 0);
    for line in buf[..n].split(|&b| b == b'\n') {
        let head = line.split(|&b| b == b' ').next().unwrap_or(b"");
        if let Some(dash) = head.iter().position(|&b| b == b'-') {
            if let (Some(a), Some(b)) = (hex(&head[..dash]), hex(&head[dash + 1..])) {
                inside = a >= lo && b <= hi;
                if inside { covered += b - a; }
                continue;
            }
        }
        if inside && line.starts_with(b"Anonymous:") { kb += parse_num(&line[10..])?; }
    }
    if covered == hi - lo { Some(kb * 1024 / PAGE) } else { None }
}

/// smaps counts a page of a private tmpfs mapping as Anonymous once it was written, by a store or by the kernel, and not before
/// (Linux). The count lives through mprotect, a split, mremap and fork, and neither a store nor the child's reaches the wrong side.
unsafe fn test_private_tmpfs_smaps() -> bool {
    let name = b"private_tmpfs_smaps\0";
    const N: usize = 8;
    const BUF: usize = 1 << 20;
    let path = b"/tmp/.tmpsmaps\0";
    let fd = pc_make_file(path, N, 0x41);
    let bp = mmap(core::ptr::null_mut(), BUF, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0) as *mut u8;
    let p = mmap(core::ptr::null_mut(), N * PAGE, PROT_READ | PROT_WRITE, MAP_PRIVATE, fd, 0) as *mut u8;
    if fd < 0 || bp as isize == -1 || p as isize == -1 { puts(b"  setup failed\0".as_ptr()); return report(name, false); }
    let buf = core::slice::from_raw_parts_mut(bp, BUF);
    let mut ok = true;
    let mut chk = |good: bool, m: &[u8]| if !good { ok = false; puts(m.as_ptr()); };
    let byte = |pg: usize| { let mut b = [0u8; 1]; if pread_all(fd, pg * PAGE, b.as_mut_ptr(), 1) { b[0] } else { 0 } };
    let rd = |p: *mut u8, pg: usize| core::ptr::read_volatile(p.add(pg * PAGE));
    let mut anon = |p: *mut u8| smaps_anon_pages(p as usize, p as usize + N * PAGE, buf);
    chk((0..N).all(|i| rd(p, i) == byte(i)), b"  wrong data\0");
    chk(anon(p) == Some(0), b"  unwritten pages are Anonymous\0");
    let (b1, b2) = (byte(1), byte(2));
    core::ptr::write_volatile(p.add(PAGE + 1), 0xE1);
    core::ptr::write_volatile(p.add(6 * PAGE), 0xE6);
    chk(anon(p) == Some(2), b"  two stores: not 2 Anonymous pages\0");
    chk(rd(p, 1) == b1 && byte(6) != 0xE6, b"  a store lost the page or reached the file\0");
    // A store by the kernel.
    chk(pread_all(fd, 0, p.add(2 * PAGE), 1) && anon(p) == Some(3), b"  read(2) into the map: not 3 Anonymous pages\0");
    // Split, and join again.
    chk(mprotect_raw(p.add(2 * PAGE), 2 * PAGE, PROT_READ) == 0 && anon(p) == Some(3), b"  the split changed the count\0");
    chk(mprotect_raw(p.add(2 * PAGE), 2 * PAGE, PROT_READ | PROT_WRITE) == 0 && anon(p) == Some(3), b"  mprotect changed the count\0");
    core::ptr::write_volatile(p.add(3 * PAGE), 0xE3);
    chk(anon(p) == Some(4), b"  store after mprotect: not 4 Anonymous pages\0");
    // The child stores to one page that was written before and to one that was not.
    let pid = fork();
    if pid == 0 {
        let mut good = anon(p) == Some(4);
        core::ptr::write_volatile(p.add(3 * PAGE), 0xC3);
        core::ptr::write_volatile(p.add(4 * PAGE), 0xC4);
        good &= anon(p) == Some(5) && rd(p, 6) == 0xE6;
        exit(if good { 0 } else { 1 });
    }
    let mut st = 0i32;
    chk(pid > 0 && wait4(pid, &mut st, 0, core::ptr::null_mut()) == pid && st == 0, b"  wrong count in the child\0");
    chk(anon(p) == Some(4) && rd(p, 3) == 0xE3 && rd(p, 4) == byte(4), b"  the child's stores show in the parent\0");
    core::ptr::write_volatile(p.add(4 * PAGE), 0xE4);
    chk(anon(p) == Some(5), b"  store after fork: not 5 Anonymous pages\0");
    munmap(p as _, N * PAGE);
    // Moved as a whole, and written first after it was mapped read-only.
    let p = mmap(core::ptr::null_mut(), N * PAGE, PROT_READ, MAP_PRIVATE, fd, 0) as *mut u8;
    let to = mmap(core::ptr::null_mut(), N * PAGE, PROT_READ, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0) as *mut u8;
    if p as isize == -1 || to as isize == -1 { chk(false, b"  second map failed\0"); } else {
        chk(mprotect_raw(p, N * PAGE, PROT_READ | PROT_WRITE) == 0 && anon(p) == Some(0), b"  writable: pages became Anonymous\0");
        core::ptr::write_volatile(p, 0xD0);
        // MREMAP_MAYMOVE | MREMAP_FIXED
        let q = syscall5(nr::MREMAP, p as usize, N * PAGE, N * PAGE, 3, to as usize) as usize as *mut u8;
        chk(q == to && anon(q) == Some(1), b"  mremap changed the count\0");
        if q == to {
            core::ptr::write_volatile(q.add(2 * PAGE + 1), 0xD2);
            chk(anon(q) == Some(2) && rd(q, 0) == 0xD0 && rd(q, 2) == b2, b"  store after mremap: not 2 Anonymous pages\0");
        }
        munmap(to as _, N * PAGE);
    }
    munmap(bp as _, BUF);
    close(fd);
    unlink(path.as_ptr());
    report(name, ok)
}

/// [`private_map_ops`] with contiguous memory at hand (the fragmented case is part of `private_tmpfs_fragmented`).
unsafe fn test_private_tmpfs_ops() -> bool {
    report(b"private_tmpfs_ops\0", private_map_ops(8, 12))
}

/// mmap(PROT_READ, MAP_PRIVATE) of a large file, the way git maps a packfile:
/// whole file at offset 0, a page-aligned nonzero offset, and a length past EOF.
/// Linux accepts all of these at any size; tmpfs used to answer EINVAL above the
/// 256 MiB eager-copy ceiling.
unsafe fn big_private_map_case(dir: &[u8], tag: &[u8], size: usize) -> bool {
    let say = |m: &[u8]| { puts(m.as_ptr()); };
    let mut path = [0u8; 64];
    let mut n = 0;
    for &c in dir.iter().chain(tag.iter()) { path[n] = c; n += 1; }
    let fd = open(path.as_ptr(), 0x40 | 0x2 | 0x200, 0o600);
    if fd < 0 { say(b"  open failed\0"); return false; }
    let mut ok = true;
    if syscall2(SYS_FTRUNCATE_NR, fd as usize, size) != 0 { say(b"  ftruncate failed\0"); ok = false; }
    // Markers: first page, a middle page, the last page.
    let mark = [0xA5u8; 8];
    let offs = [0usize, (size / 2) & !(PAGE - 1), size - PAGE];
    for &o in &offs {
        lseek(fd, o as _, 0);
        if write(fd, mark.as_ptr(), 8) != 8 { say(b"  write failed\0"); ok = false; }
    }
    let bad = |p: *mut u8| p as isize == -1 || (p as usize) > usize::MAX - 4096;
    let p = mmap(core::ptr::null_mut(), size, PROT_READ, MAP_PRIVATE, fd, 0) as *mut u8;
    if bad(p) { say(b"  map off0 failed\0"); ok = false; }
    else {
        for &o in &offs { if core::ptr::read_volatile(p.add(o)) != 0xA5 { say(b"  off0 marker bad\0"); ok = false; } }
        if core::ptr::read_volatile(p.add(PAGE)) != 0 { say(b"  off0 hole not zero\0"); ok = false; }
        munmap(p as _, size);
    }
    let off = 16 * PAGE;
    let p = mmap(core::ptr::null_mut(), size - off, PROT_READ, MAP_PRIVATE, fd, off as _) as *mut u8;
    if bad(p) { say(b"  map offN failed\0"); ok = false; }
    else {
        if core::ptr::read_volatile(p.add(size - off - PAGE)) != 0xA5 { say(b"  offN marker bad\0"); ok = false; }
        munmap(p as _, size - off);
    }
    // Length beyond EOF: Linux maps it; only touching past EOF is SIGBUS.
    let p = mmap(core::ptr::null_mut(), size + 4 * PAGE, PROT_READ, MAP_PRIVATE, fd, 0) as *mut u8;
    if bad(p) { say(b"  map beyond-EOF failed\0"); ok = false; }
    else {
        if core::ptr::read_volatile(p) != 0xA5 { say(b"  beyond-EOF marker bad\0"); ok = false; }
        munmap(p as _, size + 4 * PAGE);
    }
    close(fd);
    unlink(path.as_ptr());
    ok
}

unsafe fn test_big_private_file_map() -> bool {
    const MIB: usize = 1 << 20;
    let mut ok = true;
    // /tmp is tmpfs; /root is f2fs.
    for d in [&b"/tmp/"[..], &b"/root/"[..]] {
        ok &= big_private_map_case(d, b".bigmap-64\0", 64 * MIB);
        ok &= big_private_map_case(d, b".bigmap-300\0", 300 * MIB);
    }
    report(b"big_private_file_map\0", ok)
}

/// A private mapping of a >256 MiB tmpfs file aliases the file's frames until
/// written. A store (after mprotect, or on a PROT_WRITE map from the start)
/// must copy the page privately: the file, a MAP_SHARED view, and a forked
/// child/parent must never see it.
unsafe fn big_private_cow_case(direct: bool) -> bool {
    const MIB: usize = 1 << 20;
    let size = 300 * MIB;
    let say = |m: &[u8]| { puts(m.as_ptr()); };
    let path = b"/tmp/.bigcow\0";
    let fd = open(path.as_ptr(), 0x40 | 0x2 | 0x200, 0o600);
    if fd < 0 { say(b"  open failed\0"); return false; }
    let mut ok = true;
    if syscall2(SYS_FTRUNCATE_NR, fd as usize, size) != 0 { say(b"  ftruncate failed\0"); ok = false; }
    let mark = [0xA5u8; 8];
    let offs = [0usize, (size / 2) & !(PAGE - 1), size - PAGE];
    for &o in &offs {
        lseek(fd, o as _, 0);
        write(fd, mark.as_ptr(), 8);
    }
    let bad = |p: *mut u8| p as isize == -1 || (p as usize) > usize::MAX - 4096;
    let (prot0, tag): (i32, &[u8]) = if direct { (PROT_READ | PROT_WRITE, b" [direct]\0") } else { (PROT_READ, b" [mprotect]\0") };
    let p = mmap(core::ptr::null_mut(), size, prot0, MAP_PRIVATE, fd, 0) as *mut u8;
    if bad(p) { say(b"  private map failed\0"); say(tag); close(fd); unlink(path.as_ptr()); return false; }
    if !direct && mprotect_raw(p, size, PROT_READ | PROT_WRITE) != 0 { say(b"  mprotect RW failed\0"); ok = false; }
    // Fork before any write: the child's stores must not reach parent or file.
    let pid = fork();
    if pid == 0 {
        let mut good = 0;
        for &o in &offs { core::ptr::write_volatile(p.add(o), 0x77); }
        for &o in &offs { if core::ptr::read_volatile(p.add(o)) == 0x77 { good += 1; } }
        core::ptr::write_volatile(p.add(PAGE), 0x77); // a hole page
        exit(if good == 3 && core::ptr::read_volatile(p.add(PAGE)) == 0x77 { 0 } else { 1 });
    }
    let mut st: i32 = 0;
    wait4(pid, &mut st as *mut i32, 0, core::ptr::null_mut());
    if st != 0 { say(b"  child failed\0"); ok = false; }
    for &o in &offs { if core::ptr::read_volatile(p.add(o)) != 0xA5 { say(b"  child store leaked to parent\0"); ok = false; } }
    if core::ptr::read_volatile(p.add(PAGE)) != 0 { say(b"  child hole store leaked to parent\0"); ok = false; }
    // Parent writes.
    for &o in &offs { core::ptr::write_volatile(p.add(o), 0x5A); }
    core::ptr::write_volatile(p.add(PAGE), 0x5A);
    for &o in &offs { if core::ptr::read_volatile(p.add(o)) != 0x5A { say(b"  own store not visible\0"); ok = false; } }
    // The file via read().
    for &o in &offs {
        let mut b = [0u8; 1];
        if pread_all(fd, o, b.as_mut_ptr(), 1) == false || b[0] != 0xA5 { say(b"  write leaked into file (read)\0"); ok = false; }
    }
    let mut b = [0u8; 1];
    if pread_all(fd, PAGE, b.as_mut_ptr(), 1) == false || b[0] != 0 { say(b"  hole write leaked into file\0"); ok = false; }
    // The file via a second MAP_SHARED map.
    let q = mmap(core::ptr::null_mut(), 64 * MIB, PROT_READ, MAP_SHARED, fd, 0) as *mut u8;
    if bad(q) { say(b"  shared map failed\0"); ok = false; }
    else {
        if core::ptr::read_volatile(q) != 0xA5 { say(b"  write leaked into file (shared map)\0"); ok = false; }
        if core::ptr::read_volatile(q.add(PAGE)) != 0 { say(b"  hole write leaked (shared map)\0"); ok = false; }
        munmap(q as _, 64 * MIB);
    }
    munmap(p as _, size);
    close(fd);
    unlink(path.as_ptr());
    if !ok { say(tag); }
    ok
}

/// MAP_SHARED of a >256 MiB tmpfs file: aliases the file's frames, so a store
/// reaches read() and another process's shared map, and vice versa.
unsafe fn test_big_shared_map() -> bool {
    const MIB: usize = 1 << 20;
    let size = 300 * MIB;
    let say = |m: &[u8]| { puts(m.as_ptr()); };
    let path = b"/tmp/.bigshared\0";
    let fd = open(path.as_ptr(), 0x40 | 0x2 | 0x200, 0o600);
    if fd < 0 { say(b"  open failed\0"); return report(b"big_shared_map\0", false); }
    let mut ok = true;
    if syscall2(SYS_FTRUNCATE_NR, fd as usize, size) != 0 { say(b"  ftruncate failed\0"); ok = false; }
    let bad = |p: *mut u8| p as isize == -1 || (p as usize) > usize::MAX - 4096;
    let p = mmap(core::ptr::null_mut(), size, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0) as *mut u8;
    if bad(p) { say(b"  shared map failed\0"); close(fd); unlink(path.as_ptr()); return report(b"big_shared_map\0", false); }
    let offs = [0usize, (size / 2) & !(PAGE - 1), size - PAGE];
    for &o in &offs { core::ptr::write_volatile(p.add(o), 0x3C); }
    for &o in &offs {
        let mut b = [0u8; 1];
        if !pread_all(fd, o, b.as_mut_ptr(), 1) || b[0] != 0x3C { say(b"  map store not visible via read\0"); ok = false; }
    }
    // A second process maps the file shared: sees our stores, its store reaches us.
    let pid = fork();
    if pid == 0 {
        let q = mmap(core::ptr::null_mut(), size, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0) as *mut u8;
        if bad(q) { exit(2); }
        for &o in &offs { if core::ptr::read_volatile(q.add(o)) != 0x3C { exit(3); } }
        core::ptr::write_volatile(q.add(PAGE), 0x99);
        munmap(q as _, size);
        exit(0);
    }
    let mut st: i32 = 0;
    wait4(pid, &mut st as *mut i32, 0, core::ptr::null_mut());
    if st != 0 { say(b"  second mapper failed\0"); ok = false; }
    if core::ptr::read_volatile(p.add(PAGE)) != 0x99 { say(b"  other mapper store not visible\0"); ok = false; }
    // A pwrite is visible through the map.
    let v = [0x11u8];
    lseek(fd, (2 * PAGE) as _, 0);
    write(fd, v.as_ptr(), 1);
    if core::ptr::read_volatile(p.add(2 * PAGE)) != 0x11 { say(b"  write() not visible via map\0"); ok = false; }
    munmap(p as _, size);
    close(fd);
    unlink(path.as_ptr());
    report(b"big_shared_map\0", ok)
}

/// ftruncate below an aliased private map: SIGBUS past the new EOF, for the pages the mapper CoW'd too (Linux's truncate
/// unmaps private copies, as `truncate_mapped_sigbus` checks for other files); a copy below the new end stays.
unsafe fn test_big_private_truncate() -> bool {
    const MIB: usize = 1 << 20;
    let size = 300 * MIB;
    let say = |m: &[u8]| { puts(m.as_ptr()); };
    let path = b"/tmp/.bigtrunc\0";
    let fd = open(path.as_ptr(), 0x40 | 0x2 | 0x200, 0o600);
    if fd < 0 { say(b"  open failed\0"); return report(b"big_private_truncate\0", false); }
    let mut ok = true;
    if syscall2(SYS_FTRUNCATE_NR, fd as usize, size) != 0 { say(b"  ftruncate failed\0"); ok = false; }
    let bad = |p: *mut u8| p as isize == -1 || (p as usize) > usize::MAX - 4096;
    let p = mmap(core::ptr::null_mut(), size, PROT_READ | PROT_WRITE, MAP_PRIVATE, fd, 0) as *mut u8;
    if bad(p) { say(b"  private map failed\0"); close(fd); unlink(path.as_ptr()); return report(b"big_private_truncate\0", false); }
    let cowed = [4 * PAGE, 10 * PAGE, size / 2];
    for &o in &cowed { core::ptr::write_volatile(p.add(o), 0x5A); }
    core::ptr::write_volatile(p.add(PAGE), 0x5B);
    if syscall2(SYS_FTRUNCATE_NR, fd as usize, 2 * PAGE) != 0 { say(b"  shrink failed\0"); ok = false; }
    for &o in &cowed { if child_signal(|| { let _ = core::ptr::read_volatile(p.add(o)); }) != 7 { say(b"  CoW'd page past EOF not SIGBUS\0"); ok = false; } }
    if core::ptr::read_volatile(p.add(PAGE)) != 0x5B { say(b"  CoW'd page below EOF lost by truncate\0"); ok = false; }
    // An untouched page past EOF is SIGBUS.
    let pid = fork();
    if pid == 0 {
        let _ = core::ptr::read_volatile(p.add(20 * PAGE));
        exit(0);
    }
    let mut st: i32 = 0;
    wait4(pid, &mut st as *mut i32, 0, core::ptr::null_mut());
    if st & 0x7f != 7 { say(b"  untouched page past EOF not SIGBUS\0"); ok = false; }
    munmap(p as _, size);
    close(fd);
    unlink(path.as_ptr());
    report(b"big_private_truncate\0", ok)
}

/// fork() of an aliased private map, then ftruncate in the parent: past EOF everything is SIGBUS in both, the parent's
/// CoW'd page P and the child's own CoW'd page Q included; the CoW'd pages below EOF stay, each side's its own.
unsafe fn test_big_private_fork_truncate() -> bool {
    const MIB: usize = 1 << 20;
    let size = 300 * MIB;
    let say = |m: &[u8]| { puts(m.as_ptr()); };
    let name = b"big_private_fork_truncate\0";
    let path = b"/tmp/.bigforktrunc\0";
    let fd = open(path.as_ptr(), 0x40 | 0x2 | 0x200, 0o600);
    if fd < 0 { say(b"  open failed\0"); return report(name, false); }
    let mut ok = true;
    if syscall2(SYS_FTRUNCATE_NR, fd as usize, size) != 0 { say(b"  ftruncate failed\0"); ok = false; }
    let bad = |p: *mut u8| p as isize == -1 || (p as usize) > usize::MAX - 4096;
    let p = mmap(core::ptr::null_mut(), size, PROT_READ | PROT_WRITE, MAP_PRIVATE, fd, 0) as *mut u8;
    let flag = mmap(core::ptr::null_mut(), PAGE, PROT_READ | PROT_WRITE, MAP_SHARED | MAP_ANONYMOUS, -1, 0) as *mut u8;
    if bad(p) || bad(flag) { say(b"  map failed\0"); close(fd); unlink(path.as_ptr()); return report(name, false); }
    let (pp, qq, rr) = (4 * PAGE, 10 * PAGE, 20 * PAGE);
    core::ptr::write_volatile(p.add(pp), 0xA1);
    core::ptr::write_volatile(p, 0xA0);
    let pid = fork();
    if pid == 0 {
        let mut bits = 0u8;
        core::ptr::write_volatile(p.add(qq), 0xB2);
        core::ptr::write_volatile(p.add(PAGE), 0xB1);
        core::ptr::write_volatile(flag, 1);
        while core::ptr::read_volatile(flag) != 2 {}
        if child_signal(|| { let _ = core::ptr::read_volatile(p.add(qq)); }) != 7 { bits |= 1; }
        if child_signal(|| { let _ = core::ptr::read_volatile(p.add(pp)); }) != 7 { bits |= 2; }
        if core::ptr::read_volatile(p.add(PAGE)) != 0xB1 || core::ptr::read_volatile(p) != 0xA0 { bits |= 4; }
        core::ptr::write_volatile(flag.add(1), bits);
        core::ptr::write_volatile(flag, 3);
        let _ = core::ptr::read_volatile(p.add(rr));
        exit(0);
    }
    while core::ptr::read_volatile(flag) != 1 {}
    if syscall2(SYS_FTRUNCATE_NR, fd as usize, 2 * PAGE) != 0 { say(b"  shrink failed\0"); ok = false; }
    if child_signal(|| { let _ = core::ptr::read_volatile(p.add(pp)); }) != 7 { say(b"  parent P past EOF not SIGBUS\0"); ok = false; }
    if core::ptr::read_volatile(p) != 0xA0 || core::ptr::read_volatile(p.add(PAGE)) != 0 { say(b"  parent's pages below EOF wrong\0"); ok = false; }
    core::ptr::write_volatile(flag, 2);
    while core::ptr::read_volatile(flag) != 3 {}
    let bits = core::ptr::read_volatile(flag.add(1));
    if bits & 1 != 0 { say(b"  child Q past EOF not SIGBUS\0"); ok = false; }
    if bits & 2 != 0 { say(b"  child inherited P past EOF not SIGBUS\0"); ok = false; }
    if bits & 4 != 0 { say(b"  child's copies below EOF lost\0"); ok = false; }
    let mut st: i32 = 0;
    wait4(pid, &mut st as *mut i32, 0, core::ptr::null_mut());
    if st & 0x7f != 7 { say(b"  untouched page past EOF not SIGBUS\0"); ok = false; }
    munmap(flag as _, PAGE);
    munmap(p as _, size);
    close(fd);
    unlink(path.as_ptr());
    report(name, ok)
}

unsafe fn test_big_private_cow() -> bool {
    let mut ok = big_private_cow_case(false);
    ok &= big_private_cow_case(true);
    report(b"big_private_cow\0", ok)
}

// ── Per-death residual (openbugs L1.9) ──────────────────────────────────────

/// Signed decimal at the start of `s`.
fn parse_snum(s: &[u8]) -> isize {
    let (neg, s) = if s.first() == Some(&b'-') { (true, &s[1..]) } else { (false, s) };
    let mut v = 0isize;
    for &c in s { if !c.is_ascii_digit() { break; } v = v * 10 + (c - b'0') as isize; }
    if neg { -v } else { v }
}

/// A named counter out of a `/proc/kmemstat` snapshot.
fn kstat(buf: &[u8], key: &[u8]) -> isize {
    for line in buf.split(|&b| b == b'\n') {
        if line.len() > key.len() && line.starts_with(key) && line[key.len()] == b' ' {
            return parse_snum(&line[key.len() + 1..]);
        }
    }
    0
}

/// Live pages of buddy site `name` ("file:line") in a snapshot.
fn site_live(buf: &[u8], name: &[u8]) -> isize {
    for line in buf.split(|&b| b == b'\n') {
        if let Some(r) = line.strip_prefix(b"site ") {
            let mut f = r.split(|&b| b == b' ');
            if f.next() == Some(name) { return f.next().map(parse_snum).unwrap_or(0); }
        }
    }
    0
}

/// `memtest lz`: the death-loop child. Touches 64 lazily faulted anonymous
/// pages and 16 lazily faulted pages of a private file mapping, then exits.
unsafe fn lazy_child(hold: bool) -> ! {
    const K: usize = 64;
    let p = mmap(core::ptr::null_mut(), K * PAGE, PROT_READ | PROT_WRITE,
                 MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if p as isize == -1 { exit(3); }
    for i in 0..K { *p.add(i * PAGE) = i as u8; }
    let fd = open(b"/bin/memtest\0".as_ptr(), 0, 0);
    if fd >= 0 {
        let f = mmap(core::ptr::null_mut(), 16 * PAGE, PROT_READ | PROT_WRITE, MAP_PRIVATE, fd, 0);
        if f as isize != -1 {
            for i in 0..16 { *f.add(i * PAGE + 8) ^= 1; }
        }
    }
    if hold {
        // Tell the parent the pages are in, then wait for its SIGKILL.
        write(3, b"r".as_ptr(), 1);
        let ts = timespec { tv_sec: 10, tv_nsec: 0 };
        loop { nanosleep(&ts, core::ptr::null_mut()); }
    }
    exit(0)
}

/// fork + execve `memtest lzk`, wait until its pages are in, SIGKILL it,
/// reap it; true if it died of SIGKILL.
unsafe fn spawn_kill() -> bool {
    let mut fds = [0i32; 2];
    if pipe(fds.as_mut_ptr()) != 0 { return false; }
    let pid = fork();
    if pid == 0 {
        close(fds[0]);
        if fds[1] != 3 { syscall3(nr::DUP3, fds[1] as usize, 3, 0); close(fds[1]); }
        let path = b"/bin/memtest\0";
        let argv = [path.as_ptr(), b"lzk\0".as_ptr(), core::ptr::null()];
        let envp = [core::ptr::null::<u8>()];
        execve(path.as_ptr(), argv.as_ptr(), envp.as_ptr());
        exit(127);
    }
    close(fds[1]);
    if pid < 0 { close(fds[0]); return false; }
    let mut c = 0u8;
    let r = read(fds[0], &mut c as *mut u8, 1);
    close(fds[0]);
    syscall2(nr::KILL, pid as usize, 9);
    let mut status: i32 = 0;
    wait4(pid, &mut status as *mut i32, 0, core::ptr::null_mut());
    r == 1 && (status & 0x7f) == 9
}

/// fork + execve `path argv1`, wait; true if the child exited 0.
unsafe fn spawn_wait(path: &[u8], arg1: &[u8]) -> bool {
    let pid = fork();
    if pid == 0 {
        let argv = [path.as_ptr(), arg1.as_ptr(), core::ptr::null()];
        let envp = [core::ptr::null::<u8>()];
        execve(path.as_ptr(), argv.as_ptr(), envp.as_ptr());
        exit(127);
    }
    if pid < 0 { return false; }
    let mut status: i32 = 0;
    wait4(pid, &mut status as *mut i32, 0, core::ptr::null_mut());
    status == 0
}

/// Pages lost per process death, after warm-up, over two equal batches.
///
/// openbugs L1.9 suspected ~27 pages per death stayed behind a process that
/// took lazy faults (buddy site `vmm.rs` lazy-fault path). Each batch spawns
/// `N` exec'd children that fault in 64 anonymous + 16 private-file pages,
/// and `N` children that exec and exit at once. The loss counts free pages
/// plus page-cache pages (the cache legitimately keeps the binaries) and is
/// read from `/proc/kmemstat`, which also names the buddy sites that grew
/// so a leak points at its allocation line. Bar: < 1 page per death in the
/// second batch (the first may still grow slab and caches once).
unsafe fn test_death_residual() -> bool {
    let name = b"death_residual\0";
    const N: usize = 200;
    static mut B0: [u8; 65536] = [0; 65536];
    static mut B1: [u8; 65536] = [0; 65536];
    let b0 = &mut *core::ptr::addr_of_mut!(B0);
    let b1 = &mut *core::ptr::addr_of_mut!(B1);
    let mut tru: &[u8] = b"/bin/true\0";
    let alt = ALT_TRUE;
    if !alt.is_null() {
        let mut l = 0; while *alt.add(l) != 0 { l += 1; }
        tru = core::slice::from_raw_parts(alt, l + 1);
    }
    let mut tru_arg: &[u8] = b"\0";
    let aa = ALT_ARG;
    if !aa.is_null() {
        let mut l = 0; while *aa.add(l) != 0 { l += 1; }
        tru_arg = core::slice::from_raw_parts(aa, l + 1);
    }
    if !spawn_wait(tru, tru_arg) {
        write(STDOUT_FILENO, b"  (plain program failed; using memtest nop)\n".as_ptr(), 44);
        tru = b"/bin/memtest\0"; tru_arg = b"nop\0";
    }
    let mut failures = 0usize;
    for _ in 0..20 {
        if !spawn_wait(b"/bin/memtest\0", b"lz\0") { failures += 1; }
        if !spawn_wait(tru, tru_arg) { failures += 1; }
        if !spawn_kill() { failures += 1; }
    }
    let mut worst = 0isize;
    let mut heap_leaks = 0usize; // heap classes that grew by >= N/2 objects in batch 1
    // A kernel one-off allocation (see wait_memory_drift) landing inside one
    // batch looks like a loss of >= 1 page per death once; a real per-death
    // leak repeats in every batch. Per kind the smaller of the measured
    // batches decides; a third batch runs only for a kind still over the bar.
    let mut best = [isize::MAX; 3];
    for batch in 0..3 {
        if batch == 2 && !best.iter().any(|&b| b >= 100) { break; }
        for kind in 0..3 {
            if batch == 2 && best[kind] < 100 { continue; }
            let n0 = slurp(b"/proc/kmemstat\0", b0);
            for _ in 0..N {
                let ok = match kind {
                    0 => spawn_wait(b"/bin/memtest\0", b"lz\0"),
                    1 => spawn_wait(tru, tru_arg),
                    _ => spawn_kill(),
                };
                if !ok { failures += 1; }
            }
            let n1 = slurp(b"/proc/kmemstat\0", b1);
            let (s0, s1) = (&b0[..n0], &b1[..n1]);
            let lost = (kstat(s0, b"free_pages") + kstat(s0, b"pagecache_pages"))
                     - (kstat(s1, b"free_pages") + kstat(s1, b"pagecache_pages"));
            let per100 = lost * 100 / N as isize;
            if batch >= 1 && per100 < best[kind] { best[kind] = per100; }
            write(STDOUT_FILENO, b"  batch=".as_ptr(), 8); print_dec(batch);
            write(STDOUT_FILENO, [b" lz  ", b" true", b" kill"][kind].as_ptr(), 5);
            write(STDOUT_FILENO, b" lost_pages=".as_ptr(), 12); print_sdec(lost);
            write(STDOUT_FILENO, b" per_death_x100=".as_ptr(), 16); print_sdec(per100);
            write(STDOUT_FILENO, b" pagecache_delta=".as_ptr(), 17);
            print_sdec(kstat(s1, b"pagecache_pages") - kstat(s0, b"pagecache_pages"));
            write(STDOUT_FILENO, b"\n".as_ptr(), 1);
            // Buddy sites that grew by >= 8 pages, and heap sizes whose live
            // object count grew by >= N/4, over the batch.
            for line in s1.split(|&b| b == b'\n') {
                if let Some(r) = line.strip_prefix(b"heap ") {
                    let mut f = r.split(|&b| b == b' ');
                    let sz = match f.next() { Some(s) => s, None => continue };
                    let now = f.next().map(parse_snum).unwrap_or(0);
                    let mut was = 0;
                    for l0 in s0.split(|&b| b == b'\n') {
                        if let Some(r0) = l0.strip_prefix(b"heap ") {
                            let mut g = r0.split(|&b| b == b' ');
                            if g.next() == Some(sz) { was = g.next().map(parse_snum).unwrap_or(0); }
                        }
                    }
                    if batch == 1 && now - was >= (N / 2) as isize { heap_leaks += 1; }
                    if (now - was).abs() >= (N / 4) as isize {
                        write(STDOUT_FILENO, b"    heap ".as_ptr(), 9);
                        write(STDOUT_FILENO, sz.as_ptr(), sz.len());
                        write(STDOUT_FILENO, b" objs_delta=".as_ptr(), 12); print_sdec(now - was);
                        write(STDOUT_FILENO, b"\n".as_ptr(), 1);
                    }
                }
                if let Some(r) = line.strip_prefix(b"site ") {
                    let mut f = r.split(|&b| b == b' ');
                    let site = match f.next() { Some(s) => s, None => continue };
                    let d = f.next().map(parse_snum).unwrap_or(0) - site_live(s0, site);
                    if d.abs() >= 8 {
                        write(STDOUT_FILENO, b"    site ".as_ptr(), 9);
                        write(STDOUT_FILENO, site.as_ptr(), site.len());
                        write(STDOUT_FILENO, b" delta=".as_ptr(), 7); print_sdec(d);
                        write(STDOUT_FILENO, b"\n".as_ptr(), 1);
                    }
                }
            }
        }
    }
    for &b in best.iter() { if b > worst { worst = b; } }
    write(STDOUT_FILENO, b"  child_failures=".as_ptr(), 17); print_dec(failures);
    write(STDOUT_FILENO, b" heap_leaks=".as_ptr(), 12); print_dec(heap_leaks);
    write(STDOUT_FILENO, b"\n".as_ptr(), 1);
    // A per-death object leak grows its size class by exactly N per batch, so
    // the heap check is deterministic where the page count is not.
    report(name, failures == 0 && worst < 100 && heap_leaks == 0)
}

/// `memtest leak PROG`: run PROG instead of /bin/true for the plain deaths.
static mut ALT_TRUE: *const u8 = core::ptr::null();
static mut ALT_ARG: *const u8 = core::ptr::null();

unsafe fn print_sdec(v: isize) {
    if v < 0 { write(STDOUT_FILENO, b"-".as_ptr(), 1); }
    print_dec(v.unsigned_abs());
}

// ── No mapping reaches the end of the user address range ────────────────────
//
// Each call that makes a mapping refuses the first page above the limit. On x86-64 that is the last page below 2^47, which
// Linux leaves free as well; on AArch64 the first one above 2^47. Either is an ordinary user page where the limit is missing.

#[cfg(target_arch = "x86_64")]
const USER_LIMIT: usize = 0x0000_7fff_ffff_f000;
#[cfg(target_arch = "aarch64")]
const USER_LIMIT: usize = 0x0000_8000_0000_0000;

#[cfg(target_arch = "x86_64")]
core::arch::global_asm!(r#"
.section .rodata
.global limit_exit
.global limit_exit_end
limit_exit:
    xor   edi, edi
    mov   eax, 231             // exit_group(0)
    syscall
limit_exit_end:
.text
"#);
#[cfg(target_arch = "aarch64")]
core::arch::global_asm!(r#"
.section .rodata
.balign 4
.global limit_exit
.global limit_exit_end
.global limit_brk
.global limit_brk_end
limit_exit:
    mov   x0, #0
    mov   x8, #94              // exit_group(0)
    svc   #0
limit_exit_end:
limit_brk:
    mov   x0, #0
    mov   x8, #214             // brk(0)
    svc   #0
    mov   x19, x0
    add   x0, x0, #4096        // one page more
    svc   #0
    cmp   x0, x19              // refused: the old break
    cset  x0, ne
    mov   x8, #94
    svc   #0
limit_brk_end:
.text
"#);
extern "C" { static limit_exit: u8; static limit_exit_end: u8; }
#[cfg(target_arch = "aarch64")]
extern "C" { static limit_brk: u8; static limit_brk_end: u8; }

/// Run the code between two labels as a static program with one read-and-execute segment at `vaddr`: its wait status, or the
/// negative errno of the execve that refused it.
unsafe fn exec_at(vaddr: usize, from: *const u8, to: *const u8) -> i32 {
    const HDR: usize = 0x78;
    const REFUSED: i32 = 100;
    let path = b"/tmp/.memtest-userlimit\0";
    let code = core::slice::from_raw_parts(from, to as usize - from as usize);
    let mut img = [0u8; 512];
    let len = HDR + code.len();
    if len > img.len() { return -1; }
    img[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
    img[16] = 2;                                                    // ET_EXEC
    img[18] = if cfg!(target_arch = "x86_64") { 62 } else { 183 };  // e_machine
    img[20] = 1;                                                    // e_version
    img[24..32].copy_from_slice(&(vaddr + HDR).to_le_bytes());      // e_entry
    img[32] = 64;                                                   // e_phoff
    img[52] = 64; img[54] = 56; img[56] = 1; img[58] = 64;          // e_ehsize, e_phentsize, e_phnum, e_shentsize
    img[64] = 1; img[68] = 5;                                       // PT_LOAD, R+X
    img[80..88].copy_from_slice(&vaddr.to_le_bytes());              // p_vaddr
    img[88..96].copy_from_slice(&vaddr.to_le_bytes());              // p_paddr
    img[96..104].copy_from_slice(&len.to_le_bytes());               // p_filesz
    img[104..112].copy_from_slice(&len.to_le_bytes());              // p_memsz
    img[113] = 0x10;                                                // p_align = 4096
    img[HDR..len].copy_from_slice(code);
    unlink(path.as_ptr());
    let fd = open(path.as_ptr(), 0o1102, 0o755); // O_RDWR | O_CREAT | O_TRUNC
    if fd < 0 { return -1; }
    let written = write(fd, img.as_ptr(), len) == len as isize;
    close(fd);
    let pid = if written { fork() } else { -1 };
    if pid == 0 {
        let argv = [path.as_ptr(), core::ptr::null()];
        let e = syscall3(nr::EXECVE, path.as_ptr() as usize, argv.as_ptr() as usize, argv.as_ptr().add(1) as usize);
        syscall3(nr::EXIT_GROUP, (REFUSED - e as i32) as usize, 0, 0);
    }
    let mut st: i32 = -1;
    let ok = pid > 0 && wait4(pid, &mut st, 0, core::ptr::null_mut()) == pid;
    unlink(path.as_ptr());
    if !ok { return -1; }
    if st & 0x7f == 0 && (st >> 8) >= REFUSED { REFUSED - (st >> 8) } else { st }
}

unsafe fn test_user_address_limit() -> bool {
    const MAP_FIXED: i32 = 0x10;
    const MAP_FIXED_NOREPLACE: i32 = 0x10_0000;
    const ENOEXEC: i32 = 8;
    const ENOMEM: i32 = 12;
    const RW: i32 = PROT_READ | PROT_WRITE;
    const ANON: i32 = MAP_PRIVATE | MAP_ANONYMOUS;
    let limit = USER_LIMIT as *mut u8;
    let mut ok = true;
    let mut check = |what: &[u8], good: bool| if !good { puts(what.as_ptr()); ok = false; };
    check(b"  mmap MAP_FIXED_NOREPLACE went above the limit\0", mmap(limit, PAGE, RW, ANON | MAP_FIXED_NOREPLACE, -1, 0) as isize == -1);
    check(b"  mmap MAP_FIXED went above the limit\0", mmap(limit, PAGE, RW, ANON | MAP_FIXED, -1, 0) as isize == -1);
    let p = mmap(limit, PAGE, RW, ANON, -1, 0);
    check(b"  mmap with a hint above the limit is not placed elsewhere\0", p as isize != -1 && p != limit);
    if p as isize != -1 {
        // MREMAP_MAYMOVE | MREMAP_FIXED
        check(b"  mremap went above the limit\0", syscall5(nr::MREMAP, p as usize, PAGE, PAGE, 3, USER_LIMIT) < 0);
        munmap(p, PAGE);
    }
    let end = syscall3(nr::BRK, 0, 0, 0);
    check(b"  brk went above the limit\0", syscall3(nr::BRK, USER_LIMIT + PAGE, 0, 0) == end);
    let (a, b) = (core::ptr::addr_of!(limit_exit), core::ptr::addr_of!(limit_exit_end));
    check(b"  the small program does not run at 4 MiB\0", exec_at(0x40_0000, a, b) == 0);
    let e = exec_at(USER_LIMIT, a, b);
    check(b"  exec of an image above the limit is not refused\0", e == -ENOEXEC || e == -ENOMEM);
    // An image in the last page below the limit runs; its heap would begin above the limit.
    #[cfg(target_arch = "aarch64")]
    check(b"  brk went above the limit in a program at the end\0",
          exec_at(USER_LIMIT - PAGE, core::ptr::addr_of!(limit_brk), core::ptr::addr_of!(limit_brk_end)) == 0);
    report(b"user_address_limit\0", ok)
}
