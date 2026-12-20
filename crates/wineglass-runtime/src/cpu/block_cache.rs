//! Decoded-instruction cache study (agent block_cache).
//!
//! The interpreter's real cache is `memory::code_cache::CodeCache`: a 32-set
//! two-way cache of decoded 4 KiB pages (1024 words), filled by
//! `GuestMemory::instruction` and invalidated page-wide on ANY write to the
//! page. This module (a) pins invalidation correctness with tests against the
//! public `GuestMemory` API, (b) measures hit/miss behaviour, and (c) holds
//! `WriteThroughCache`, a counted candidate that patches cached words in place
//! instead of dropping the page, with a before/after benchmark.
//!
//! Only compiled for tests until `#[cfg(test)] mod block_cache;` is added to
//! cpu.rs (see the agent log, "Requested integration").

/// Counters a cache exposes through a stats function.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct CacheStats {
    pub hits: u64,
    pub misses: u64,
    /// Writes that dropped or patched a page actually present in the cache.
    pub invalidations: u64,
    /// Writes that touched no cached page (no work needed).
    pub write_skips: u64,
}

impl CacheStats {
    pub fn hit_rate(&self) -> f64 {
        let total = self.hits + self.misses;
        if total == 0 {
            0.0
        } else {
            self.hits as f64 / total as f64
        }
    }
}

const PAGE: usize = 4096;
const WORDS: usize = PAGE / 4;
const SETS: usize = 32;

#[derive(Debug)]
struct Way {
    tag: Option<u64>,
    words: Box<[u32; WORDS]>,
}

/// Same geometry as the shipped cache (32 sets x 2 ways, MRU first) but a
/// write patches only the touched words of a resident page, so stores to a
/// code page (literal pools, jump tables, JIT-style patching, stack/data
/// sharing a page) do not force a 1024-word re-decode on the next fetch.
#[derive(Debug)]
pub struct WriteThroughCache {
    sets: Vec<[Way; 2]>,
    stats: CacheStats,
}

impl Default for WriteThroughCache {
    fn default() -> Self {
        let way = || Way {
            tag: None,
            words: Box::new([0; WORDS]),
        };
        Self {
            sets: (0..SETS).map(|_| [way(), way()]).collect(),
            stats: CacheStats::default(),
        }
    }
}

impl WriteThroughCache {
    /// Stats function required by the task.
    pub fn stats(&self) -> CacheStats {
        self.stats
    }

    /// Fetch word `index` of page `tag`; `page` supplies bytes on a miss.
    pub fn get(&mut self, tag: u64, index: usize, page: &[u8; PAGE]) -> u32 {
        let set = &mut self.sets[tag as usize & (SETS - 1)];
        if set[0].tag == Some(tag) {
            self.stats.hits += 1;
            return set[0].words[index];
        }
        if set[1].tag == Some(tag) {
            self.stats.hits += 1;
            set.swap(0, 1);
            return set[0].words[index];
        }
        self.stats.misses += 1;
        set.swap(0, 1); // evict the older way, keep the previous MRU as way 1
        for (w, b) in set[0].words.iter_mut().zip(page.chunks_exact(4)) {
            *w = u32::from_le_bytes(b.try_into().unwrap());
        }
        set[0].tag = Some(tag);
        set[0].words[index]
    }

    /// Call AFTER a store of `len` bytes at page offset `off` (same page).
    /// `page` is the post-write page content.
    pub fn after_write(&mut self, tag: u64, off: usize, len: usize, page: &[u8; PAGE]) {
        let set = &mut self.sets[tag as usize & (SETS - 1)];
        let Some(way) = set.iter_mut().find(|w| w.tag == Some(tag)) else {
            self.stats.write_skips += 1;
            return;
        };
        self.stats.invalidations += 1;
        for i in off / 4..=(off + len - 1) / 4 {
            way.words[i] = u32::from_le_bytes(page[i * 4..i * 4 + 4].try_into().unwrap());
        }
    }

    /// Unmap/release/remap: the whole page must go.
    pub fn drop_page(&mut self, tag: u64) {
        let set = &mut self.sets[tag as usize & (SETS - 1)];
        let mut hit = false;
        for w in set.iter_mut().filter(|w| w.tag == Some(tag)) {
            w.tag = None;
            hit = true;
        }
        if hit {
            self.stats.invalidations += 1;
        } else {
            self.stats.write_skips += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::GuestMemory;
    use std::time::Instant;

    const BASE: u64 = 0x1_0000;

    fn mem(pages: u64) -> GuestMemory {
        let mut m = GuestMemory::new();
        m.map_region(BASE, pages * 4096);
        m
    }

    #[test]
    fn self_modifying_store_is_seen_by_next_fetch() {
        let mut m = mem(2);
        m.write_u32(BASE, 0xd503_201f).unwrap();
        assert_eq!(m.instruction(BASE).unwrap(), 0xd503_201f); // cached
        for (i, v) in [0xd65f_03c0u32, 0x1111_1111, 0x2222_2222]
            .into_iter()
            .enumerate()
        {
            match i {
                0 => m.write_u32(BASE, v).unwrap(),
                1 => m.write_bytes(BASE, &v.to_le_bytes()).unwrap(),
                _ => {
                    // byte and halfword stores into a cached word
                    m.write_u16(BASE, v as u16).unwrap();
                    m.write_u16(BASE + 2, (v >> 16) as u16).unwrap();
                }
            }
            assert_eq!(m.instruction(BASE).unwrap(), v, "store kind {i}");
            assert_eq!(m.instruction(BASE).unwrap(), v);
        }
        m.write_u8(BASE + 3, 0x7f).unwrap();
        assert_eq!(m.instruction(BASE).unwrap(), 0x7f22_2222);
    }

    #[test]
    fn cross_page_write_and_move_bytes_invalidate_both_pages() {
        let mut m = mem(2);
        let (a, b) = (BASE + 4092, BASE + 4096);
        assert_eq!(m.instruction(a).unwrap(), 0);
        assert_eq!(m.instruction(b).unwrap(), 0);
        // Pages were never written, so they are unallocated; write then cache.
        m.write_bytes(BASE, &[0; 8192]).unwrap();
        m.instruction(a).unwrap();
        m.instruction(b).unwrap();
        // Straddling store (unaligned, 8 bytes spanning the page boundary).
        m.write_u64(BASE + 4092, 0xaaaa_bbbb_cccc_dddd).unwrap();
        assert_eq!(m.instruction(a).unwrap(), 0xcccc_dddd);
        assert_eq!(m.instruction(b).unwrap(), 0xaaaa_bbbb);
        // memmove-style copy onto code (dlopen/relocation style).
        m.write_bytes(BASE + 0x100, &[1, 2, 3, 4, 5, 6, 7, 8])
            .unwrap();
        m.instruction(BASE + 0x200).unwrap();
        m.move_bytes(BASE + 0x200, BASE + 0x100, 8).unwrap();
        assert_eq!(m.instruction(BASE + 0x200).unwrap(), 0x0403_0201);
        assert_eq!(m.instruction(BASE + 0x204).unwrap(), 0x0807_0605);
        // Large move (snapshot path).
        let big: Vec<u8> = (0..512u32).map(|i| i as u8).collect();
        m.write_bytes(BASE + 0x400, &big).unwrap();
        m.instruction(BASE + 0x900).unwrap();
        m.move_bytes(BASE + 0x900, BASE + 0x400, 512).unwrap();
        assert_eq!(m.instruction(BASE + 0x900).unwrap(), 0x0302_0100);
    }

    #[test]
    fn scratch_release_and_reallocation_never_serves_stale_code() {
        let mut m = GuestMemory::new();
        let s = m.allocate_scratch(4096).unwrap();
        m.write_u32(s, 0xdead_beef).unwrap();
        assert_eq!(m.instruction(s).unwrap(), 0xdead_beef);
        m.release_scratch(s);
        assert!(m.instruction(s).is_err(), "unmapped page must fault");
        let s2 = m.allocate_scratch(4096).unwrap();
        assert_eq!(s2, s, "same range is reused");
        assert_eq!(
            m.instruction(s2).unwrap(),
            0,
            "fresh page is zero, not stale"
        );
    }

    #[test]
    fn mprotect_style_rewrite_of_many_pages_stays_coherent() {
        // Cache more pages than the 64 cache slots, rewrite all, re-fetch.
        let n = 200u64;
        let mut m = mem(n);
        for p in 0..n {
            m.write_u32(BASE + p * 4096, p as u32).unwrap();
        }
        for round in 1..4u32 {
            for p in 0..n {
                assert_eq!(
                    m.instruction(BASE + p * 4096).unwrap(),
                    (p as u32) + (round - 1) * 1000
                );
            }
            for p in 0..n {
                m.write_bytes(BASE + p * 4096, &((p as u32) + round * 1000).to_le_bytes())
                    .unwrap();
            }
        }
    }

    #[test]
    fn real_cache_matches_raw_reads_under_random_ops() {
        let mut m = mem(70);
        let mut x = 0x1234_5678_9abc_def0u64;
        let mut rnd = move || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        for _ in 0..200_000 {
            let r = rnd();
            let addr = BASE + (r >> 8) % (70 * 4096 - 16);
            match r % 5 {
                0 => m.write_u8(addr, rnd() as u8).unwrap(),
                1 => m.write_u32(addr, rnd() as u32).unwrap(),
                2 => m.write_u64(addr, rnd()).unwrap(),
                3 => m
                    .write_bytes(addr, &rnd().to_le_bytes()[..(r as usize >> 40) % 9])
                    .unwrap(),
                _ => {
                    let a = addr & !3;
                    assert_eq!(
                        m.instruction(a).unwrap(),
                        m.read_u32(a).unwrap(),
                        "pc {a:#x}"
                    );
                }
            }
        }
    }

    #[test]
    fn write_through_cache_matches_raw_reads_under_random_ops() {
        let mut raw = vec![0u8; 70 * PAGE];
        let mut c = WriteThroughCache::default();
        let mut x = 0x0fed_cba9_8765_4321u64;
        let mut rnd = move || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        let page_of = |raw: &Vec<u8>, p: usize| -> [u8; PAGE] {
            raw[p * PAGE..(p + 1) * PAGE].try_into().unwrap()
        };
        for _ in 0..200_000 {
            let r = rnd();
            let p = (r >> 8) as usize % 70;
            let off = (r >> 20) as usize % PAGE;
            if r % 3 == 0 {
                let len = (1 + (r >> 40) as usize % 8).min(PAGE - off);
                for i in 0..len {
                    raw[p * PAGE + off + i] = rnd() as u8;
                }
                let pg = page_of(&raw, p);
                c.after_write(p as u64, off, len, &pg);
            } else {
                let i = off / 4;
                let pg = page_of(&raw, p);
                let want = u32::from_le_bytes(
                    raw[p * PAGE + i * 4..p * PAGE + i * 4 + 4]
                        .try_into()
                        .unwrap(),
                );
                assert_eq!(c.get(p as u64, i, &pg), want);
            }
        }
        let s = c.stats();
        assert!(s.hits + s.misses > 0 && s.invalidations > 0);
    }

    #[test]
    fn write_through_drop_page_forces_refill() {
        let mut c = WriteThroughCache::default();
        let mut pg = [0u8; PAGE];
        assert_eq!(c.get(5, 0, &pg), 0);
        pg[0] = 9;
        c.drop_page(5);
        assert_eq!(c.get(5, 0, &pg), 9);
        assert_eq!(c.stats().misses, 2);
    }

    /// Before/after numbers. Run: cargo test -p wineglass-runtime --offline
    /// --locked block_cache::tests::bench -- --nocapture
    #[test]
    fn bench_hit_rate_loop_with_stores_to_code_page() {
        const FETCHES: u64 = 2_000_000;
        // Scenario: 64-instruction loop; every `period` fetches a store hits
        // the same page (literal pool / self-patching counter).
        for period in [0u64, 1000, 100, 10] {
            let mut m = mem(1);
            m.write_bytes(BASE, &[0; 4096]).unwrap();
            let fills0 = m.code_cache_fill_count();
            let t = Instant::now();
            let mut sum = 0u64;
            for n in 0..FETCHES {
                if period != 0 && n % period == 0 {
                    m.write_u32(BASE + 0xf00, n as u32).unwrap();
                }
                sum += m.instruction(BASE + (n % 64) * 4).unwrap() as u64;
            }
            let before = t.elapsed();
            let misses = m.code_cache_fill_count() - fills0;

            let mut raw = [0u8; PAGE];
            let mut c = WriteThroughCache::default();
            let t = Instant::now();
            let mut sum2 = 0u64;
            for n in 0..FETCHES {
                if period != 0 && n % period == 0 {
                    raw[0xf00..0xf04].copy_from_slice(&(n as u32).to_le_bytes());
                    c.after_write(BASE / 4096, 0xf00, 4, &raw);
                }
                sum2 += c.get(BASE / 4096, ((n % 64) * 1) as usize, &raw) as u64;
            }
            let after = t.elapsed();
            assert_eq!(sum, sum2);
            let s = c.stats();
            println!(
                "store_period={period:>5} fetches={FETCHES} | before(shipped): misses={misses} hit_rate={:.4} {:?} | after(write-through): misses={} hit_rate={:.4} invalidations={} {:?}",
                1.0 - misses as f64 / FETCHES as f64,
                before,
                s.misses,
                s.hit_rate(),
                s.invalidations,
                after
            );
        }
    }
}
