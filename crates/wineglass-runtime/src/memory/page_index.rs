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
        (
            (base / LEAF_LEN) as usize,
            (base / PAGE_SIZE) as usize % PAGES_PER_LEAF,
        )
    }

    #[inline]
    pub(super) fn get(&self, base: &u64) -> Option<&Page> {
        if *base < DENSE_END {
            let (i, j) = Self::indices(*base);
            return self.dense.as_ref()?.get(i)?.as_ref()?.pages[j].as_ref();
        }
        self.high.get(base)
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
