//! Sorted, immutable 4096-ID pages. Holes never allocate full records.
//! Only nonempty pages are stored, so a high watermark is not an allocation size.
use super::{invalid, Result};

const PAGE: u64 = 4096;
const MISSING: u16 = u16::MAX;

#[cfg_attr(feature = "bench-snapshot", derive(serde::Serialize, serde::Deserialize))]
struct Page<T> {
    number: u64,
    base: usize,
    // Full pages need no indirection. Sparse pages keep sorted low IDs.
    offsets: Box<[u16]>,
    values: Box<[T]>,
}

impl<T> Page<T> {
    fn get(&self, low: u16) -> Option<(usize, &T)> {
        let slot = match self.offsets.len() {
            0 => low as usize,
            n if n == PAGE as usize => self.offsets[low as usize] as usize,
            _ => self.offsets.binary_search(&low).ok()?,
        };
        Some((self.base + slot, self.values.get(slot)?))
    }
}

#[cfg_attr(feature = "bench-snapshot", derive(serde::Serialize, serde::Deserialize))]
pub(super) struct Table<T> {
    pages: Vec<Page<T>>,
    pub len: usize,
}

impl<T> Table<T> {
    pub fn get(&self, id: u64) -> Option<&T> {
        self.indexed(id).map(|(_, v)| v)
    }

    pub fn indexed(&self, id: u64) -> Option<(usize, &T)> {
        let number = id / PAGE;
        let page = match self.pages.get(number as usize) {
            Some(p) if p.number == number => p,
            _ => {
                &self.pages[self
                    .pages
                    .binary_search_by_key(&number, |p| p.number)
                    .ok()?]
            }
        };
        page.get((id % PAGE) as u16)
    }

    pub fn bytes(&self) -> usize {
        self.pages.capacity() * size_of::<Page<T>>()
            + self
                .pages
                .iter()
                .map(|p| size_of_val(&*p.offsets) + size_of_val(&*p.values))
                .sum::<usize>()
    }

    pub fn load(mut next: impl FnMut() -> Result<Option<(u64, T)>>) -> Result<Self> {
        let mut table = Self {
            pages: Vec::new(),
            len: 0,
        };
        let mut pending = next()?;
        let mut lows = Vec::with_capacity(PAGE as usize);
        while let Some((id, _)) = &pending {
            let number = id / PAGE;
            // Predict dense runs without allocating a full page for sparse IDs.
            let dense = lows.len() > PAGE as usize / 2;
            let mut values = Vec::with_capacity(if dense { PAGE as usize } else { 0 });
            lows.clear();
            while pending.as_ref().is_some_and(|(id, _)| id / PAGE == number) {
                let (id, value) = pending.take().unwrap();
                lows.push((id % PAGE) as u16);
                values.push(value);
                pending = next()?;
                if pending.as_ref().is_some_and(|(n, _)| *n <= id) {
                    return Err(invalid("duplicate or unordered ID"));
                }
            }
            let offsets = if lows.len() == PAGE as usize {
                Box::default()
            } else if lows.len() <= 256 {
                lows.as_slice().into()
            } else {
                let mut slots = vec![MISSING; PAGE as usize];
                for (i, &low) in lows.iter().enumerate() {
                    slots[low as usize] = i as u16;
                }
                slots.into_boxed_slice()
            };
            table.len += values.len();
            table.pages.push(Page {
                number,
                base: table.len - values.len(),
                offsets,
                values: values.into_boxed_slice(),
            });
        }
        Ok(table)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn full_holey_sparse_and_distant_pages() {
        let far = i64::MAX as u64;
        let ids = (0..PAGE)
            .chain((PAGE..2 * PAGE).step_by(3))
            .chain([3 * PAGE + 2, far]);
        let mut pairs = ids.map(|id| (id, id));
        let t = Table::load(|| Ok(pairs.next())).unwrap();
        for id in 0..4 * PAGE {
            let present =
                id < PAGE || (id < 2 * PAGE && (id - PAGE) % 3 == 0) || id == 3 * PAGE + 2;
            assert_eq!(t.get(id).copied(), present.then_some(id));
        }
        assert_eq!(t.get(far), Some(&far));
        assert_eq!(t.get(far - 1), None);
        assert!(t.bytes() < 60000);
    }
}
