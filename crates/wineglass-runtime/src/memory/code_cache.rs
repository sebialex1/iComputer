//! Small two-way cache of raw ARM64 instruction words.
//! Replacing an index never invalidates another guest page at that index.

use super::PAGE_SIZE;

const SETS: usize = 32;
const WORDS_PER_PAGE: usize = PAGE_SIZE as usize / 4;

#[derive(Debug)]
struct CachedPage {
    tag: Option<u64>,
    words: Box<[u32; WORDS_PER_PAGE]>,
}

#[derive(Debug, Default)]
struct Set {
    recent: Option<CachedPage>,
    other: Option<CachedPage>,
}

#[derive(Debug, Default)]
pub(super) struct CodeCache([Set; SETS]);

impl CodeCache {
    #[inline]
    pub(super) fn get(&mut self, tag: u64, index: usize) -> Option<u32> {
        let set = &mut self.0[tag as usize & (SETS - 1)];
        if let Some(page) = &set.recent {
            if page.tag == Some(tag) {
                return Some(page.words[index]);
            }
        }
        let other = set.other.as_ref()?;
        if other.tag != Some(tag) {
            return None;
        }
        let word = other.words[index];
        std::mem::swap(&mut set.recent, &mut set.other);
        Some(word)
    }

    /// The caller has already checked that the whole page is mapped and not
    /// present in either way. Reuse an evicted or invalidated decode buffer.
    pub(super) fn fill(&mut self, tag: u64, index: usize, bytes: &[u8; PAGE_SIZE as usize]) -> u32 {
        let set = &mut self.0[tag as usize & (SETS - 1)];
        if set.recent.as_ref().is_some_and(|page| page.tag.is_some()) {
            std::mem::swap(&mut set.recent, &mut set.other);
        }
        let page = set.recent.get_or_insert_with(|| CachedPage {
            tag: None,
            words: Box::new([0; WORDS_PER_PAGE]),
        });
        for (word, input) in page.words.iter_mut().zip(bytes.chunks_exact(4)) {
            *word = u32::from_le_bytes(input.try_into().unwrap());
        }
        page.tag = Some(tag);
        page.words[index]
    }

    #[inline]
    pub(super) fn invalidate(&mut self, tag: u64) {
        let set = &mut self.0[tag as usize & (SETS - 1)];
        if let Some(page) = &mut set.recent {
            if page.tag == Some(tag) {
                page.tag = None;
                if set.other.as_ref().is_some_and(|page| page.tag.is_some()) {
                    std::mem::swap(&mut set.recent, &mut set.other);
                }
                return;
            }
        }
        if let Some(page) = &mut set.other {
            if page.tag == Some(tag) {
                page.tag = None;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn code_cache_retains_most_recent_way_and_reuses_decode_storage() {
        let mut cache = CodeCache::default();
        let a = 1;
        let b = a + SETS as u64;
        let c = b + SETS as u64;
        let mut bytes = [0; PAGE_SIZE as usize];
        bytes[..4].copy_from_slice(&0x1122_3344u32.to_le_bytes());
        assert_eq!(cache.fill(a, 0, &bytes), 0x1122_3344);
        bytes[..4].copy_from_slice(&0x5566_7788u32.to_le_bytes());
        assert_eq!(cache.fill(b, 0, &bytes), 0x5566_7788);
        assert_eq!(cache.get(a, 0), Some(0x1122_3344));
        let displaced = cache.0[1].other.as_ref().unwrap().words.as_ptr();
        bytes[..4].copy_from_slice(&0x99aa_bbccu32.to_le_bytes());
        assert_eq!(cache.fill(c, 0, &bytes), 0x99aa_bbcc);
        assert_eq!(
            cache.0[1].recent.as_ref().unwrap().words.as_ptr(),
            displaced
        );
        assert_eq!(cache.get(b, 0), None);
        assert_eq!(cache.get(a, 0), Some(0x1122_3344));
        assert_eq!(cache.get(c, 0), Some(0x99aa_bbcc));
    }
}
