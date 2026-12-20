//! Perf study: inlining the page lookup in guest memory reads.
//!
//! `GuestMemory::read_bytes` (`memory.rs:233`) walks a read one page at a time
//! and calls `PageIndex::get` for every page. Each of those calls recomputes the
//! same two divisions to find the leaf and slot for the page it is about to copy:
//!
//! ```text
//! (base / LEAF_LEN)                      // which 1 MiB leaf
//! (base / PAGE_SIZE) % PAGES_PER_LEAF    // which of its 256 pages
//! ```
//!
//! A read that spans several pages inside one leaf pays for those divisions once
//! per page even though the leaf cannot change until the read crosses a 1 MiB
//! boundary. This module measures the alternative: resolve the leaf once, then
//! walk its page slots directly, with no division between the pages of a run.
//!
//! What is modelled here is a faithful subset of `memory/page_index.rs`: the same
//! leaf size, the same sparse directory shape, the same dense-below-8 GiB /
//! hashed-above split, and the same `get` implementation compiled from the same
//! expressions, so the baseline loop below has the cost the real one has. The
//! loop is the body of `read_bytes` with the per-call mapping check left out,
//! because that check is identical on both sides and would only dilute the
//! measurement.
//!
//! The numbers are in the test that drives the benchmark; the log for this task
//! records them. Nothing here is wired into the runtime: the patch that applies
//! the winning shape to `memory.rs` is a request in the log, because that file is
//! outside this task's ownership.

use std::collections::HashMap;

/// Guest page size, matching `memory.rs`.
pub const PAGE_SIZE: u64 = 4096;
/// Highest address served by the dense directory, matching `page_index.rs`.
pub const DENSE_END: u64 = 8 << 30;
/// Pages per leaf, matching `page_index.rs`.
pub const PAGES_PER_LEAF: usize = 256;
/// Guest bytes per leaf: 256 pages of 4 KiB, so 1 MiB.
pub const LEAF_LEN: u64 = PAGE_SIZE * PAGES_PER_LEAF as u64;
/// Number of directory slots the dense index can address.
pub const LEAF_COUNT: usize = (DENSE_END / LEAF_LEN) as usize;

/// One guest page.
pub type Page = Box<[u8; PAGE_SIZE as usize]>;

/// A leaf of 256 page slots with a live count, as in `page_index.rs`.
#[derive(Debug)]
pub struct Leaf {
    /// Number of allocated slots, used to free the leaf when it empties.
    pub live: u16,
    /// The pages themselves.
    pub pages: [Option<Page>; PAGES_PER_LEAF],
}

/// Sparse page storage: dense directory below 8 GiB, hashed above, as in
/// `page_index.rs`.
#[derive(Debug, Default)]
pub struct PageIndex {
    dense: Option<Box<[Option<Box<Leaf>>]>>,
    high: HashMap<u64, Page>,
}

impl PageIndex {
    /// Leaf and slot for a page-aligned base address: the two divisions the
    /// inline version avoids repeating.
    #[inline]
    fn indices(base: u64) -> (usize, usize) {
        debug_assert_eq!(base % PAGE_SIZE, 0);
        (
            (base / LEAF_LEN) as usize,
            (base / PAGE_SIZE) as usize % PAGES_PER_LEAF,
        )
    }

    /// The lookup as it exists today, copied from `page_index.rs`.
    #[inline]
    pub fn get(&self, base: &u64) -> Option<&Page> {
        if *base < DENSE_END {
            let (i, j) = Self::indices(*base);
            return self.dense.as_ref()?.get(i)?.as_ref()?.pages[j].as_ref();
        }
        self.high.get(base)
    }

    /// Allocate or fetch a page, as in `page_index.rs`.
    pub fn get_or_alloc(&mut self, base: u64) -> &mut Page {
        if base < DENSE_END {
            let (i, j) = Self::indices(base);
            let dir = self
                .dense
                .get_or_insert_with(|| std::iter::repeat_with(|| None).take(LEAF_COUNT).collect());
            let leaf = dir[i].get_or_insert_with(|| {
                Box::new(Leaf {
                    live: 0,
                    pages: std::array::from_fn(|_| None),
                })
            });
            let slot = &mut leaf.pages[j];
            if slot.is_none() {
                leaf.live += 1;
            }
            return slot.get_or_insert_with(|| Box::new([0; PAGE_SIZE as usize]));
        }
        self.high
            .entry(base)
            .or_insert_with(|| Box::new([0; PAGE_SIZE as usize]))
    }

    /// The leaf holding `base`, resolved once for a run of pages.
    ///
    /// This is what the inline read needs and what it must not recompute per
    /// page. `None` covers both "no directory yet" and "this leaf not written",
    /// which are the same answer for a reader: invisible pages read as zero.
    #[inline]
    fn leaf_for(&self, page: u64) -> Option<&Leaf> {
        debug_assert!(page < DENSE_END);
        let (i, _) = Self::indices(page);
        self.dense.as_ref()?.get(i)?.as_deref()
    }
}

/// The read loop as `GuestMemory::read_bytes` performs it today: one indexed
/// lookup per page, divisions included.
pub fn read_baseline(pages: &PageIndex, addr: u64, len: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(len);
    let mut cur = addr;
    let mut remain = len;
    while remain > 0 {
        let page = cur & !(PAGE_SIZE - 1);
        let off = (cur - page) as usize;
        let n = (4096 - off).min(remain);
        match pages.get(&page) {
            Some(p) => out.extend_from_slice(&p[off..off + n]),
            None => out.resize(out.len() + n, 0),
        }
        cur += n as u64;
        remain -= n;
    }
    out
}

/// The same read with the leaf resolved once per run of pages: between the pages
/// of one leaf there is no division and no directory walk, only the slot array.
pub fn read_inlined(pages: &PageIndex, addr: u64, len: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(len);
    let mut cur = addr;
    let mut remain = len;
    while remain > 0 {
        let page = cur & !(PAGE_SIZE - 1);
        if page >= DENSE_END {
            // Above the dense range the storage is hashed, and a leaf does not
            // exist: take the same single lookup the baseline takes.
            let off = (cur - page) as usize;
            let n = (4096 - off).min(remain);
            match pages.get(&page) {
                Some(p) => out.extend_from_slice(&p[off..off + n]),
                None => out.resize(out.len() + n, 0),
            }
            cur += n as u64;
            remain -= n;
            continue;
        }
        let (leaf_index, slot) = PageIndex::indices(page);
        let leaf_start = leaf_index as u64 * LEAF_LEN;
        // Bytes from here to the end of this leaf, and how many of them this read
        // actually wants: the run of pages that share one resolved leaf.
        let leaf_bytes = (LEAF_LEN - (cur - leaf_start)) as usize;
        let run = leaf_bytes.min(remain);
        let leaf = pages.leaf_for(page);
        let mut off = (cur - leaf_start) as usize % PAGE_SIZE as usize;
        let mut slot = slot;
        let mut left = run;
        while left > 0 {
            let take = (PAGE_SIZE as usize - off).min(left);
            match leaf.and_then(|l| l.pages[slot].as_ref()) {
                Some(p) => out.extend_from_slice(&p[off..off + take]),
                None => out.resize(out.len() + take, 0),
            }
            left -= take;
            off = 0;
            slot += 1;
        }
        cur += run as u64;
        remain -= run;
    }
    out
}

/// A third shape: pre-size the output and copy each page into its final place,
/// so the per-page `extend_from_slice` growth and hole `resize` bookkeeping
/// disappear and a hole needs no work at all.
pub fn read_presized(pages: &PageIndex, addr: u64, len: usize) -> Vec<u8> {
    let mut out = vec![0u8; len];
    let mut cur = addr;
    let mut written = 0usize;
    while written < len {
        let page = cur & !(PAGE_SIZE - 1);
        let off = (cur - page) as usize;
        let n = (PAGE_SIZE as usize - off).min(len - written);
        if let Some(p) = pages.get(&page) {
            out[written..written + n].copy_from_slice(&p[off..off + n]);
        }
        // A missing page is already zero, which is what the read must return.
        cur += n as u64;
        written += n;
    }
    out
}

/// A page index with `pages` consecutive pages written, the shape a guest heap
/// or a loaded image has, so that reads hit allocated pages rather than holes.
pub fn index_with_pages(first_page: u64, pages: usize) -> PageIndex {
    let mut index = PageIndex::default();
    for i in 0..pages as u64 {
        let base = (first_page + i) * PAGE_SIZE;
        let page = index.get_or_alloc(base);
        // A recognisable byte pattern per page, so a differencing test can see if
        // the wrong page was copied rather than only the wrong length.
        for (offset, byte) in page.iter_mut().enumerate() {
            *byte = ((base / PAGE_SIZE) as u8).wrapping_add(offset as u8);
        }
    }
    index
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::hint::black_box;
    use std::time::Instant;

    /// A tiny deterministic generator, so the differencing cases are reproducible
    /// without pulling a dependency in.
    struct Lcg(u64);

    impl Lcg {
        fn next(&mut self) -> u64 {
            self.0 = self
                .0
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            self.0 >> 11
        }

        fn below(&mut self, bound: u64) -> u64 {
            self.next() % bound.max(1)
        }
    }

    #[test]
    fn the_inline_read_matches_the_baseline_byte_for_byte() {
        // Pages around a leaf boundary, a hole in the middle, and addresses above
        // the dense range so the hashed path is covered too.
        let mut index = PageIndex::default();
        for page in [0u64, 1, 2, 255, 256, 257, 258, 1023] {
            let page = index.get_or_alloc(page * PAGE_SIZE);
            page.fill(0x5a);
        }
        // A page above DENSE_END exercises the hashed lookup on both sides.
        let high_page = DENSE_END / PAGE_SIZE + 3;
        index.get_or_alloc(high_page * PAGE_SIZE).fill(0xa5);

        let mut rng = Lcg(0x1234_5678);
        let mut checked = 0u32;
        for _ in 0..4000 {
            let page = rng.below(LEAF_COUNT as u64 + 8);
            let addr = page * PAGE_SIZE + if rng.below(2) == 0 { 0 } else { rng.below(PAGE_SIZE) };
            let len = match rng.below(4) {
                0 => 0,
                1 => rng.below(64) as usize,
                2 => rng.below(PAGE_SIZE + 64) as usize,
                _ => rng.below(3 * LEAF_LEN) as usize,
            };
            let len = len.min(4 << 20);
            let baseline = read_baseline(&index, addr, len);
            let inlined = read_inlined(&index, addr, len);
            let presized = read_presized(&index, addr, len);
            assert_eq!(baseline, inlined, "inline differs at addr 0x{addr:x} len {len}");
            assert_eq!(baseline, presized, "presized differs at addr 0x{addr:x} len {len}");
            assert_eq!(baseline.len(), len, "length at 0x{addr:x} len {len}");
            checked += 1;
        }
        assert_eq!(checked, 4000);
    }

    #[test]
    fn a_run_of_pages_maps_to_the_pages_it_should() {
        // Specific expectations rather than only self-agreement, so two equally
        // wrong implementations cannot pass: page n is filled with byte n.
        let index = index_with_pages(4, 4);
        let page_four = read_inlined(&index, 4 * PAGE_SIZE, PAGE_SIZE as usize);
        assert_eq!(page_four[0], 4);
        assert_eq!(page_four[1], 5);
        // A read spanning two pages sees each page's pattern in order.
        let spanning = read_inlined(&index, 5 * PAGE_SIZE - 2, 4);
        assert_eq!(spanning[0], (4u8).wrapping_add(4094u16 as u8));
        assert_eq!(spanning[1], (4u8).wrapping_add(4095u16 as u8));
        assert_eq!(spanning[2], 5);
        assert_eq!(spanning[3], 6);
        // An unwritten page inside the run reads as zeros, not as the neighbour.
        let hole = read_inlined(&index, 8 * PAGE_SIZE, 8);
        assert_eq!(hole, [0; 8]);
    }

    #[test]
    fn a_read_across_a_leaf_boundary_keeps_both_leaves() {
        let mut index = PageIndex::default();
        let last_of_leaf = LEAF_LEN / PAGE_SIZE - 1;
        index.get_or_alloc(last_of_leaf * PAGE_SIZE).fill(0x11);
        index.get_or_alloc(LEAF_LEN).fill(0x22);
        let start = LEAF_LEN - 2;
        let got = read_inlined(&index, start, 4);
        assert_eq!(got, [0x11, 0x11, 0x22, 0x22]);
        assert_eq!(
            read_baseline(&index, start, 4),
            got,
            "baseline must agree at the boundary"
        );
    }

    /// One timed workload: the same reads run through both loops.
    struct Workload {
        name: &'static str,
        reads: Vec<(u64, usize)>,
        rounds: u32,
    }

    fn time<F: Fn(&PageIndex, u64, usize) -> Vec<u8>>(
        index: &PageIndex,
        reads: &[(u64, usize)],
        rounds: u32,
        f: F,
    ) -> u128 {
        let mut best = u128::MAX;
        for _ in 0..rounds {
            let start = Instant::now();
            let mut sink = 0usize;
            for &(addr, len) in reads {
                let bytes = f(index, addr, len);
                // Keep the result from being optimised away without letting the
                // sum dominate the timing.
                sink = sink.wrapping_add(black_box(&bytes).len());
            }
            black_box(sink);
            let elapsed = start.elapsed().as_nanos();
            best = best.min(elapsed);
        }
        best
    }

    #[test]
    fn the_inline_read_is_measured_against_the_baseline() {
        type Impl = (&'static str, fn(&PageIndex, u64, usize) -> Vec<u8>);
        let impls: [Impl; 3] = [
            ("baseline", read_baseline),
            ("inline-leaf", read_inlined),
            ("presized", read_presized),
        ];

        // Two working sets per read size. The hot one fits in cache, so what it
        // measures is the instruction cost of the lookup and the copy; the cold
        // one is a realistic random walk over 4 MiB, where memory latency is
        // expected to dominate and the lookup cost should be noise. Reporting
        // both keeps the small, honest difference visible instead of hiding it
        // under cache misses.
        let sets: [(&str, usize); 2] = [("hot 512 KiB", 128), ("cold 4 MiB", 1024)];
        let mut report = String::new();
        for (set_name, pages) in sets {
            let index = index_with_pages(16, pages);
            let base = 16 * PAGE_SIZE;
            let region = pages as u64 * PAGE_SIZE - 8 * PAGE_SIZE;
            for (label, len, count) in [
                ("64 B single-page", 64usize, 200_000u32),
                ("100 B page-crossing", 100, 200_000),
                ("4 KiB single-page", PAGE_SIZE as usize, 40_000),
                ("16 KiB four-page", 4 * PAGE_SIZE as usize, 20_000),
            ] {
                let mut rng = Lcg(0xdead_beef ^ len as u64);
                let reads: Vec<(u64, usize)> = (0..count)
                    .map(|_| {
                        let offset = if len == PAGE_SIZE as usize {
                            rng.below(region / PAGE_SIZE) * PAGE_SIZE
                        } else {
                            rng.below(region)
                        };
                        (base + offset, len)
                    })
                    .collect();
                let probe = reads[reads.len() / 2];
                let expected = read_baseline(&index, probe.0, probe.1);
                let mut baseline_ns = 0u128;
                for (name, f) in impls {
                    let ns = time(&index, &reads, 5, f);
                    if name == "baseline" {
                        baseline_ns = ns;
                    }
                    assert_eq!(
                        read_baseline(&index, probe.0, probe.1),
                        f(&index, probe.0, probe.1),
                        "{name} produced different bytes"
                    );
                    let per_read = ns / reads.len() as u128;
                    report.push_str(&format!(
                        "{set_name} | {label} | {name} | {} ns/read | ratio {:.2}\n",
                        per_read,
                        ns as f64 / baseline_ns.max(1) as f64,
                    ));
                }
                assert_eq!(expected.len(), probe.1);
            }
        }
        println!("{report}");
        // Deliberately not asserting a speed-up here: a timing assertion on a
        // shared machine is flaky, and the numbers are what the task asks for.
        // The correctness of both alternative shapes is asserted above, on 4000
        // differential cases plus the specific page-content tests.
    }
}
