//! Lazily allocated direct page index for ordinary guest addresses.
//! (Heap/stack are below 2 GiB and many arm64 images start at 4 GiB.)
//! Higher addresses retain the original hashed sparse storage.
use super::PAGE_SIZE;
use std::collections::HashMap;

const DENSE_END: u64 = 8 << 30;
const PAGES_PER_LEAF: usize = 256;
const LEAF_LEN: u64 = PAGE_SIZE * PAGES_PER_LEAF as u64;
const LEAF_COUNT: usize = (DENSE_END / LEAF_LEN) as usize;
type Page = Box<[u8; PAGE_SIZE as usize]>;

#[derive(Debug)]
struct Leaf {
    live: u16,
    pages: [Option<Page>; PAGES_PER_LEAF],
}

#[derive(Debug, Default)]
pub(super) struct PageIndex {
    // At most 64 KiB of directory slots on 64-bit hosts. Leaf metadata is
    // created only when the corresponding 1 MiB guest band is first written.
    dense: Option<Box<[Option<Box<Leaf>>]>>,
    high: HashMap<u64, Page>,
}

impl PageIndex {
    #[inline]
    fn indices(base: u64) -> (usize, usize) {
        debug_assert_eq!(base % PAGE_SIZE, 0);
        // 4 KiB pages, 256 pages (1 MiB) per leaf: shifts, not divisions.
        ((base >> 20) as usize, ((base >> 12) & 0xff) as usize)
    }

    #[inline]
    pub(super) fn get(&self, base: &u64) -> Option<&Page> {
        if *base < DENSE_END {
            let (i, j) = Self::indices(*base);
            return self.dense.as_ref()?.get(i)?.as_ref()?.pages[j].as_ref();
        }
        self.high.get(base)
    }

    /// Fill `dst` with guest bytes starting at `addr`; unallocated pages in a
    /// mapped range read as zero. Dense runs resolve their 1 MiB leaf once and
    /// walk page slots directly, instead of recomputing leaf/slot indices (and
    /// the directory walk) for every page of a multi-page read.
    pub(super) fn copy_to(&self, mut addr: u64, mut dst: &mut [u8]) {
        while !dst.is_empty() {
            let page = addr & !(PAGE_SIZE - 1);
            let off = (addr - page) as usize;
            if page < DENSE_END {
                let (leaf_index, mut slot) = Self::indices(page);
                let leaf_start = leaf_index as u64 * LEAF_LEN;
                let run = dst.len().min((LEAF_LEN - (addr - leaf_start)) as usize);
                let (head, tail) = dst.split_at_mut(run);
                let leaf = self
                    .dense
                    .as_ref()
                    .and_then(|d| d.get(leaf_index))
                    .and_then(|l| l.as_deref());
                let mut written = 0usize;
                let mut off = off;
                while written < head.len() {
                    let take = (PAGE_SIZE as usize - off).min(head.len() - written);
                    match leaf.and_then(|l| l.pages[slot].as_ref()) {
                        Some(p) => {
                            head[written..written + take].copy_from_slice(&p[off..off + take])
                        }
                        None => head[written..written + take].fill(0),
                    }
                    written += take;
                    off = 0;
                    slot += 1;
                }
                dst = tail;
                addr += run as u64;
                continue;
            }
            let take = (PAGE_SIZE as usize - off).min(dst.len());
            match self.high.get(&page) {
                Some(p) => dst[..take].copy_from_slice(&p[off..off + take]),
                None => dst[..take].fill(0),
            }
            addr += take as u64;
            dst = &mut dst[take..];
        }
    }

    #[inline]
    pub(super) fn get_or_alloc(&mut self, base: u64) -> &mut Page {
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

    pub(super) fn remove(&mut self, base: &u64) {
        if *base < DENSE_END {
            let (i, j) = Self::indices(*base);
            if let Some(slot) = self.dense.as_mut().and_then(|d| d.get_mut(i)) {
                if let Some(leaf) = slot {
                    if leaf.pages[j].take().is_some() {
                        leaf.live -= 1;
                    }
                    if leaf.live == 0 {
                        *slot = None;
                    }
                }
            }
        } else {
            self.high.remove(base);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dense_leaves_and_high_pages_are_sparse_independent_and_reclaimed() {
        let mut pages = PageIndex::default();
        let low = DENSE_END - PAGE_SIZE;
        let neighbor = low - PAGE_SIZE;
        let high = DENSE_END;
        assert!(pages.dense.is_none());
        assert!(pages.get(&low).is_none());
        assert!(pages.get(&high).is_none());
        assert!(pages.dense.is_none());

        pages.get_or_alloc(low)[0] = 1;
        pages.get_or_alloc(low)[1] = 9;
        pages.get_or_alloc(neighbor)[0] = 2;
        pages.get_or_alloc(high)[0] = 3;
        assert_eq!(pages.get(&low).unwrap()[..2], [1, 9]);
        assert_eq!(pages.get(&neighbor).unwrap()[0], 2);
        assert_eq!(pages.get(&high).unwrap()[0], 3);

        pages.remove(&low);
        pages.remove(&low);
        assert!(pages.get(&low).is_none());
        assert_eq!(pages.get(&neighbor).unwrap()[0], 2);
        pages.remove(&neighbor);
        assert!(pages.dense.as_ref().unwrap()[LEAF_COUNT - 1].is_none());
        assert_eq!(pages.get(&high).unwrap()[0], 3);

        pages.remove(&high);
        assert!(pages.get(&high).is_none());
        assert_eq!(pages.get_or_alloc(low)[..2], [0, 0]);
        assert_eq!(pages.get_or_alloc(high)[0], 0);
    }
}
