//! Group-wise submission pipelining (`sendprep`): splits a large title
//! submission's command lists at safe closed prefix boundaries so each group
//! goes to the host GPU queue as soon as it is prepared while the CPU prepares
//! the next group in parallel.
//!
//! Planning and all groups execute under a single `host.submitted` lock hold so
//! no other submission path (`drain_held`, `execute_own`, `watch_values`, or the
//! other queue) can interleave between groups or invalidate the `LINE` snapshot.
//!
//! A cut between `lists[..j]` and `lists[j..]` is taken only when the suffix
//! cannot invalidate or depend on the prefix's preparation:
//! - No `Step::Run` (arbitrary title memory write) in the suffix;
//! - No title buffer copy (`Step::Copy`) in the suffix overlapping any
//!   `watch::PAGE`-aligned range read by the prefix;
//! - No read in the suffix overlapping any `watch::PAGE`-aligned write (GPU
//!   write, readback, or in-flight card copy) produced by the prefix (with
//!   same-copy refreshes distinguished via `touches_other`);
//! - No non-carded `Shadow` refreshed in both the prefix and the suffix
//!   (preventing write-after-read into host-readable shadow memory while the
//!   prefix is still executing on the GPU).

use crate::object::This;
use std::sync::atomic::Ordering::Acquire;
use std::sync::OnceLock;

/// Choose two groups on CPUs with at most 12 logical threads: that keeps
/// overlap useful without multiplying queue submissions on the 6C/12T class.
/// Larger CPUs retain three groups. The setting is runtime-only.
fn parts() -> usize {
    static PARTS: OnceLock<usize> = OnceLock::new();
    *PARTS.get_or_init(|| {
        let logical = std::thread::available_parallelism().map_or(16, |n| n.get());
        let asked = std::env::var("LARP_SEND_AS_PREPARED_PARTS").ok();
        parts_for(logical, asked.as_deref())
    })
}

fn parts_for(logical: usize, asked: Option<&str>) -> usize {
    asked
        .and_then(|value| value.trim().parse::<usize>().ok())
        .unwrap_or(if logical <= 12 { 2 } else { 3 })
        .clamp(2, 3)
}

/// Keep small submissions intact: on <=16 logical threads, lower thresholds
/// over-split frames into many queue submissions and add CPU/driver overhead.
fn min_weight() -> u64 {
    static MIN: OnceLock<u64> = OnceLock::new();
    *MIN.get_or_init(|| {
        std::env::var("LARP_SEND_AS_PREPARED_MIN_WEIGHT")
            .ok()
            .and_then(|v| v.trim().parse().ok())
            .filter(|&v| v != 0)
            .unwrap_or_else(|| {
                let logical = std::thread::available_parallelism().map_or(16, |n| n.get());
                if logical <= 16 { 512 } else { 256 }
            })
    })
}
/// Maximum outstanding queue submissions before keeping the next batch whole.
/// A zero value disables the gate; two is the conservative default for the 6C/12T target.
fn max_inflight() -> u64 {
    static MAX: OnceLock<u64> = OnceLock::new();
    *MAX.get_or_init(|| {
        std::env::var("LARP_SEND_AS_PREPARED_MAX_INFLIGHT")
            .ok()
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(2)
    })
}

/// Queue depth is only a scheduling hint: don't split another submission while
/// the GPU already has the configured number of batches outstanding.
fn should_split(sent: u64, max_inflight: u64, completed: impl FnOnce() -> u64) -> bool {
    max_inflight == 0 || sent < max_inflight || sent.saturating_sub(completed()) < max_inflight
}

/// Maximum failed cut checks before sending the remainder as one group.
const MAX_TRIES: usize = 4;

const K_REFRESH: u8 = 0;
const K_COPY: u8 = 1;
const K_FILL: u8 = 2;
const K_HOST: u8 = 3;

/// Aligns `[from, to)` outward to `crate::watch::PAGE` (64 KiB) boundaries so
/// overlap checks match the page granularity of `watch` / `Shadow::copy_stale`.
#[inline]
fn page_align(from: usize, to: usize) -> (usize, usize) {
    let page = crate::watch::PAGE;
    let mask = page - 1;
    let a = from & !mask;
    let b = to.saturating_add(mask) & !mask;
    (a, b.max(a))
}

#[derive(Default)]
struct Summary {
    weight: u64,
    /// A step that may write title memory anywhere (`Step::Run`).
    run: bool,
    /// What its steps read: `(copy_ptr for Refresh/Exact else 0, from, to, kind)` (page-aligned).
    reads: Vec<(usize, usize, usize, u8)>,
    /// What it writes for later preparation to see: `(owner_copy_ptr else 0, from, to)` (page-aligned).
    writes: Vec<(usize, usize, usize)>,
    /// Title memory ranges its buffer copies write: `(from, to)` (page-aligned).
    title_writes: Vec<(usize, usize)>,
    /// Non-carded `Shadow` pointers refreshed in this list (cannot be refreshed
    /// again in a later group while the earlier group is still reading them).
    non_carded_refreshes: Vec<usize>,
}

fn summary(
    hosts: &[&super::HostList],
    line: Option<(&[(usize, usize)], &[(usize, usize, usize)])>,
) -> Summary {
    use super::Step;
    let mut s = Summary::default();
    for h in hosts {
        let d = h.deferred();
        s.weight += 1;
        for step in &d.copies {
            s.weight += 1;
            match step {
                &Step::Copy(dst, src, len, _) => {
                    s.weight += (len >> 16) as u64;
                    let src_end = src.saturating_add(len);
                    let dst_end = dst.saturating_add(len);
                    let (sa, sb) = page_align(src, src_end);
                    let (da, db) = page_align(dst, dst_end);
                    s.reads.push((0, sa, sb, K_COPY));
                    s.reads.push((0, da, db, K_COPY));
                    s.title_writes.push((da, db));
                    if let Some((w, _)) = line
                        && (super::touches(w, src, src_end) || super::touches(w, dst, dst_end))
                    {
                        s.writes.push((0, da, db));
                    }
                }
                &Step::Fill(_, src, len, _) => {
                    s.weight += (len >> 16) as u64;
                    let (sa, sb) = page_align(src, src.saturating_add(len));
                    s.reads.push((0, sa, sb, K_FILL));
                }
                &Step::HostRead(src, len, _) => {
                    let (sa, sb) = page_align(src, src.saturating_add(len));
                    s.reads.push((0, sa, sb, K_HOST));
                }
                Step::Refresh(copy, address, len, _) | Step::Exact(copy, address, len, _) => {
                    let (from, to) = (*address, address.saturating_add(*len));
                    let (pa, pb) = page_align(from, to);
                    let mine = std::sync::Arc::as_ptr(copy) as usize;
                    s.reads.push((mine, pa, pb, K_REFRESH));
                    if !copy.carded() && !s.non_carded_refreshes.contains(&mine) {
                        s.non_carded_refreshes.push(mine);
                    }
                    if matches!(step, Step::Refresh(..))
                        && let Some((w, by)) = line
                        && super::touches_other(w, by, mine, from, to)
                    {
                        for &(o, a, b) in by.iter().filter(|&&(o, a, b)| o != mine && a < to && from < b) {
                            let (oa, ob) = page_align(a.max(from), b.min(to));
                            s.writes.push((o, oa, ob));
                        }
                    }
                }
                Step::GpuWrite(copy, address, len) => {
                    let (wa, wb) = page_align(*address, address.saturating_add(*len));
                    s.writes.push((std::sync::Arc::as_ptr(copy) as usize, wa, wb));
                }
                Step::Run(_) => s.run = true,
                Step::Host(_) => {}
            }
        }
        for &(_, at, [row, rows, pitch]) in d.backs.iter() {
            if row > 0 && rows > 0 {
                let span = rows.saturating_sub(1).saturating_mul(pitch).saturating_add(row);
                let (ba, bb) = page_align(at, at.saturating_add(span));
                s.writes.push((0, ba, bb));
            }
        }
    }
    s
}

#[derive(Default)]
struct Prefix {
    written: Vec<(usize, usize)>,
    by_copy: Vec<(usize, usize, usize)>,
    read: Vec<(usize, usize)>,
    non_carded_refreshes: Vec<usize>,
}

impl Prefix {
    fn take(&mut self, s: &Summary) {
        super::join_ranges(&mut self.written, s.writes.iter().map(|&(_, a, b)| (a, b)));
        super::join_copy_ranges(&mut self.by_copy, s.writes.iter().copied());
        super::join_ranges(&mut self.read, s.reads.iter().map(|&(_, a, b, _)| (a, b)));
        for &copy in &s.non_carded_refreshes {
            if !self.non_carded_refreshes.contains(&copy) {
                self.non_carded_refreshes.push(copy);
            }
        }
    }
}

/// Whether `[from, to)` of `copy` overlaps a prefix write belonging to `copy`
/// itself.
fn touches_same(by_copy: &[(usize, usize, usize)], copy: usize, from: usize, to: usize) -> bool {
    copy != 0
        && from < to
        && by_copy
            .iter()
            .any(|&(owner, a, b)| owner == copy && a < to && b > from)
}

/// Returns `true` if `rest` is closed against `p` (safe to cut before `rest`).
fn is_cut_safe(p: &Prefix, rest: &[Summary]) -> bool {
    if rest.iter().any(|s| s.run) {
        return false;
    }
    if !p.non_carded_refreshes.is_empty()
        && rest
            .iter()
            .flat_map(|s| s.non_carded_refreshes.iter())
            .any(|copy| p.non_carded_refreshes.contains(copy))
    {
        return false;
    }
    if rest.iter().flat_map(|s| s.title_writes.iter()).any(|&(a, b)| super::touches(&p.read, a, b)) {
        return false;
    }
    if p.written.is_empty() {
        return true;
    }
    // Page-aligned per-shadow refresh envelopes across the suffix (`(copy, min, max, count)`),
    // matching `Batch::add`'s `[min(from), max(to)]` widening.
    // - Cross-copy (`touches_other`): any suffix refresh envelope meeting a
    //   prefix write of *another* shadow or read-back blocks the cut.
    // - Same-copy (`touches_same`): a single same-copy refresh is safe, but a
    //   *widened* envelope (`count > 1`) spanning across a prefix `GpuWrite` of
    //   that same shadow would cause `Batch::update` to re-upload the intermediate
    //   stale host page over the bytes the prefix GPU write just produced.
    let mut envelopes: Vec<(usize, usize, usize, usize)> = Vec::new();
    for s in rest {
        for &(copy, a, b, kind) in &s.reads {
            if kind == K_REFRESH {
                if let Some(entry) = envelopes.iter_mut().find(|e| e.0 == copy) {
                    entry.1 = entry.1.min(a);
                    entry.2 = entry.2.max(b);
                    entry.3 += 1;
                } else {
                    envelopes.push((copy, a, b, 1));
                }
            }
        }
    }
    for &(copy, ea, eb, count) in &envelopes {
        if super::touches_other(&p.written, &p.by_copy, copy, ea, eb) {
            return false;
        }
        if count > 1 && touches_same(&p.by_copy, copy, ea, eb) {
            return false;
        }
    }
    for s in rest {
        for &(_, a, b, kind) in &s.reads {
            if kind != K_REFRESH && super::touches(&p.written, a, b) {
                return false;
            }
        }
    }
    true
}

/// Computes group boundaries `[0, ..., sums.len()]` for `sums`.
fn plan_bounds(sums: &[Summary]) -> Vec<usize> {
    plan_bounds_for_parts(sums, min_weight(), parts())
}

/// Deterministic three-part planner used by the safety regression tests.
#[cfg(test)]
fn plan_bounds_at(sums: &[Summary], threshold: u64) -> Vec<usize> {
    plan_bounds_for_parts(sums, threshold, 3)
}

fn plan_bounds_for_parts(sums: &[Summary], threshold: u64, parts: usize) -> Vec<usize> {
    let n = sums.len();
    if n < 2 {
        return vec![0, n];
    }
    let total: u64 = sums.iter().map(|s| s.weight).sum();
    if total < threshold {
        return vec![0, n];
    }
    let parts = parts.clamp(2, 3);
    let targets = [if parts == 2 { total >> 1 } else { total >> 2 }, total >> 1];
    let target_count = parts - 1;
    let mut bounds = vec![0];
    let mut t = 0;
    let mut weight = 0u64;
    let mut prefix = Prefix::default();
    let mut tries = 0;
    for j in 1..n {
        weight += sums[j - 1].weight;
        prefix.take(&sums[j - 1]);
        if t >= target_count || weight < targets[t] {
            continue;
        }
        if is_cut_safe(&prefix, &sums[j..]) {
            bounds.push(j);
            while t < target_count && weight >= targets[t] {
                t += 1;
            }
        } else {
            tries += 1;
            if tries >= MAX_TRIES {
                break;
            }
        }
    }
    bounds.push(n);
    bounds
}

/// Estimates submission weight directly from title lists before allocating
/// the nested host-list vectors and per-list summaries. Small submissions
/// therefore take the unchanged one-shot path with less CPU and allocator work.
fn quick_weight(lists: &[This], threshold: u64) -> bool {
    let mut weight = 0u64;
    for &list in lists {
        // Visit the closed list's host parts in place: the pre-check must not
        // allocate the Vec that the old path used before deciding to split.
        let complete = crate::list::visit_host_lists(list, |host| {
            let deferred = host.deferred();
            weight = weight.saturating_add(1 + deferred.copies.len() as u64);
            if weight >= threshold {
                return false;
            }
            for step in &deferred.copies {
                match step {
                    &super::Step::Copy(_, _, len, _) | &super::Step::Fill(_, _, len, _) => {
                        weight = weight.saturating_add((len >> 16) as u64);
                        if weight >= threshold {
                            return false;
                        }
                    }
                    _ => {}
                }
            }
            true
        });
        if !complete {
            return true;
        }
    }
    false
}

/// Splits `lists` into safe closed groups when worthwhile and sends each group
/// atomically under a single `host.submitted` lock hold via `execute_late_locked`.
pub(crate) fn execute(host: &super::Host, lists: &[This], queue: usize) {
    host.send_late(queue, |submitted| execute_locked(host, submitted, lists, queue));
}

fn execute_locked(host: &super::Host, submitted: &mut [u64; 2], lists: &[This], queue: usize) -> usize {
    let n = lists.len();
    if n < 2 || (1..n).any(|i| !lists[i].is_null() && lists[..i].contains(&lists[i])) {
        let (taken, order) = crate::list::detach(lists);
        return host.execute_late_locked(submitted, taken, order, queue, [0; 2]);
    }
    // Keep the submission whole when earlier splits are still in flight.
    // The full-batch path preserves the existing safe list ordering; it only
    // skips another early split while the queue is already backed up.
    let sent = host.signalled[queue].load(Acquire);
    if !should_split(sent, max_inflight(), || {
        // SAFETY: this is a read-only query of the live queue fence.
        unsafe { host.fences[queue].GetCompletedValue() }
    }) {
        let (taken, order) = crate::list::detach(lists);
        return host.execute_late_locked(submitted, taken, order, queue, [0; 2]);
    }
    let threshold = min_weight();
    if !quick_weight(lists, threshold) {
        let (taken, order) = crate::list::detach(lists);
        return host.execute_late_locked(submitted, taken, order, queue, [0; 2]);
    }
    let hosts: Vec<Vec<&super::HostList>> = lists.iter().map(|&l| crate::list::host_lists_of(l)).collect();
    let (written, by_copy) = {
        let line = super::line();
        (line.written.clone(), line.by_copy.clone())
    };
    let sums: Vec<Summary> = hosts.iter().map(|h| summary(h, Some((&written, &by_copy)))).collect();
    let bounds = plan_bounds(&sums);
    let mut total_lists = 0;
    for pair in bounds.windows(2) {
        let (taken, order) = crate::list::detach(&lists[pair[0]..pair[1]]);
        total_lists += host.execute_late_locked(submitted, taken, order, queue, [0; 2]);
    }
    total_lists
}

#[cfg(test)]
mod tests {
    use super::{K_COPY, K_REFRESH, Summary, page_align, parts_for, plan_bounds_at, plan_bounds_for_parts, should_split};

    #[test]
    fn queue_backlog_keeps_the_next_submission_whole() {
        assert!(should_split(0, 2, || unreachable!()));
        assert!(should_split(1, 2, || unreachable!()));
        assert!(!should_split(2, 2, || 0));
        assert!(should_split(2, 2, || 1));
        assert!(!should_split(3, 2, || 0));
        assert!(should_split(3, 2, || 2));
        assert!(should_split(3, 0, || unreachable!()));
    }

    #[test]
    fn splits_independent_heavy_lists_into_groups() {
        let sums: Vec<Summary> = (0..8)
            .map(|_| Summary { weight: 20, ..Default::default() })
            .collect();
        let bounds = plan_bounds_at(&sums, 96);
        assert_eq!(bounds, vec![0, 2, 4, 8]);
    }

    #[test]
    fn two_part_planner_keeps_one_safe_midpoint() {
        let sums: Vec<Summary> = (0..8)
            .map(|_| Summary { weight: 20, ..Default::default() })
            .collect();
        assert_eq!(plan_bounds_for_parts(&sums, 96, 2), vec![0, 4, 8]);
    }

    #[test]
    fn part_count_defaults_to_two_on_twelve_threads_and_can_be_overridden() {
        assert_eq!(parts_for(12, None), 2);
        assert_eq!(parts_for(16, None), 3);
        assert_eq!(parts_for(12, Some("3")), 3);
        assert_eq!(parts_for(16, Some("2")), 2);
        assert_eq!(parts_for(12, Some("invalid")), 2);
    }

    #[test]
    fn refuses_cut_when_suffix_has_run_or_overlapping_write() {
        // Suffix with `Step::Run` blocks all cuts before it.
        let mut sums: Vec<Summary> = (0..8)
            .map(|_| Summary { weight: 20, ..Default::default() })
            .collect();
        sums[7].run = true;
        assert_eq!(plan_bounds_at(&sums, 96), vec![0, 8]);

        // Suffix title write overlapping prefix read (even on different bytes
        // within the same 64 KiB watch::PAGE) blocks the cut.
        let mut sums2: Vec<Summary> = (0..4)
            .map(|_| Summary { weight: 32, ..Default::default() })
            .collect();
        let (ra, rb) = page_align(0x10_0000, 0x10_0100);
        let (wa, wb) = page_align(0x10_8000, 0x10_8100);
        sums2[0].reads.push((0, ra, rb, K_COPY));
        sums2[3].title_writes.push((wa, wb));
        assert_eq!(plan_bounds_at(&sums2, 96), vec![0, 4]);

        // Suffix refresh of another copy overlapping prefix GPU write blocks cut,
        // while same-copy refresh (carded) allows cut.
        let mut sums3: Vec<Summary> = (0..4)
            .map(|_| Summary { weight: 32, ..Default::default() })
            .collect();
        sums3[0].writes.push((0xAAA, 0x40000, 0x50000));
        sums3[3].reads.push((0xBBB, 0x40000, 0x50000, K_REFRESH));
        assert_eq!(plan_bounds_at(&sums3, 96), vec![0, 4]);

        sums3[3].reads[0].0 = 0xAAA;
        assert!(plan_bounds_at(&sums3, 96).len() > 2);

        // Non-carded shadow refreshed in both prefix and suffix blocks the cut
        // (prevents WAR into host-readable shadow memory while prefix runs on GPU).
        let mut sums4: Vec<Summary> = (0..4)
            .map(|_| Summary { weight: 32, ..Default::default() })
            .collect();
        sums4[0].non_carded_refreshes.push(0xCCC);
        sums4[3].non_carded_refreshes.push(0xCCC);
        assert_eq!(plan_bounds_at(&sums4, 96), vec![0, 4]);
    }

    #[test]
    fn refuses_cut_when_disjoint_suffix_refreshes_envelope_covers_prefix_write() {
        // Kronik19's exact same-copy envelope case:
        // - Prefix list 0: Step::GpuWrite(S, 0x40000..0x50000)
        // - Suffix list 2: Step::Refresh(S, 0x30000..0x31000) and Step::Refresh(S, 0x60000..0x61000)
        // Neither suffix refresh touches [0x40000..0x50000) on its own, but
        // `Batch::add` widens S's refresh to [0x30000..0x61000), which covers
        // the prefix write. Both cuts before list 2 (`j = 1` and `j = 2`) must
        // be refused.
        let mut sums: Vec<Summary> = (0..3)
            .map(|_| Summary { weight: 32, ..Default::default() })
            .collect();
        sums[0].writes.push((0xAAA, 0x40000, 0x50000));
        sums[1].reads.push((0xAAA, 0x30000, 0x31000, K_REFRESH));
        sums[2].reads.push((0xAAA, 0x30000, 0x31000, K_REFRESH));
        sums[2].reads.push((0xAAA, 0x60000, 0x61000, K_REFRESH));

        let mut p1 = super::Prefix::default();
        p1.take(&sums[0]);
        assert!(!super::is_cut_safe(&p1, &sums[1..]));

        p1.take(&sums[1]);
        assert!(!super::is_cut_safe(&p1, &sums[2..]));
        assert_eq!(plan_bounds_at(&sums, 96), vec![0, 3]);

        // Cross-copy envelope case: S_a written in prefix at [0x40000..0x50000),
        // S_b refreshed in suffix at [0x30000..0x31000) and [0x60000..0x61000).
        let mut cross: Vec<Summary> = (0..2)
            .map(|_| Summary { weight: 64, ..Default::default() })
            .collect();
        cross[0].writes.push((0xAAA, 0x40000, 0x50000));
        cross[1].reads.push((0xBBB, 0x30000, 0x31000, K_REFRESH));
        cross[1].reads.push((0xBBB, 0x60000, 0x61000, K_REFRESH));
        assert_eq!(plan_bounds_at(&cross, 96), vec![0, 2]);
    }
}
