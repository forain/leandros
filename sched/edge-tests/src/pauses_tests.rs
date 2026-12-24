use crate::pauses::{joined, longest, meanwhile, without, Look};

const MS: u64 = 1_000_000;

#[test]
fn a_wait_without_a_pause_counts_in_full() {
    assert_eq!(longest(&[(10 * MS, 123 * MS), (0, MS)], vec![]), 113 * MS);
    // Pauses before and after it are no excuse.
    assert_eq!(longest(&[(200 * MS, 320 * MS)], vec![(0, 200 * MS), (320 * MS, 900 * MS)]), 120 * MS);
}

#[test]
fn only_the_part_inside_the_wait_is_taken_off() {
    assert_eq!(longest(&[(100 * MS, 213 * MS)], vec![(105 * MS, 211 * MS)]), 7 * MS);
    assert_eq!(without((100, 200), &[(50, 120), (190, 400)]), 70);
    assert_eq!(without((100, 200), &[(0, 1000)]), 0);
}

#[test]
fn a_pause_that_two_cpus_saw_is_taken_off_once() {
    assert_eq!(joined(vec![(40, 90), (10, 50), (90, 95), (200, 210)]), [(10, 95), (200, 210)]);
    assert_eq!(longest(&[(0, 200 * MS)], vec![(10 * MS, 60 * MS), (11 * MS, 61 * MS), (10 * MS, 60 * MS)]), 149 * MS);
}

#[test]
fn a_pause_in_one_wait_does_not_excuse_another() {
    assert_eq!(longest(&[(0, 150 * MS), (500 * MS, 650 * MS)], vec![(0, 150 * MS)]), 150 * MS);
}

#[test]
fn what_went_on_during_a_wait() {
    let look = |at, took, cpu1| Look { at, took, withheld: [0, cpu1, 0, 0] };
    let l = [look(0, 0, 0), look(10, 100, 5), look(20, 100, 5), look(30, 100, 9), look(40, 700, 9)];
    // Nobody had the lock, and a CPU was kept from running.
    assert_eq!(meanwhile((12, 28), &l), Some((0, [0, 4, 0, 0])));
    assert_eq!(meanwhile((10, 40), &l), Some((600, [0, 4, 0, 0])));
    // Not looked at from before to after.
    assert_eq!(meanwhile((35, 41), &l), None);
}
