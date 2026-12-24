//! The extent allocator of the table area: free runs of pages, best fit, coalesced on free. Rebuilt from the
//! manifest at recovery ([`Extents::reserve`] per live table), so it is never written to disk.

use alloc::collections::BTreeMap;

use crate::Extent;

/// Why an extent was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExtentError {
    /// Zero pages, or past the end of the area.
    Range,
    /// It overlaps an extent in use ([`reserve`](Extents::reserve)) or a free one ([`free`](Extents::free): a double
    /// free).
    Overlap,
}

/// How fragmented the free space is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Fragmentation {
    pub free_pages: u64,
    /// Free runs.
    pub free_extents: usize,
    /// The longest free run: the largest table that can still be written.
    pub largest_free: u64,
}

impl Fragmentation {
    /// Share of the free space outside the longest run, in per mille (0: one run; near 1000: dust).
    pub fn per_mille(&self) -> u64 {
        ((self.free_pages - self.largest_free) * 1000).checked_div(self.free_pages).unwrap_or(0)
    }
}

/// The free runs of an area of `total` pages.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Extents {
    total: u64,
    /// Free runs by first page; never adjacent (coalesced) and never overlapping.
    free: BTreeMap<u64, u64>,
    free_pages: u64,
}

impl Extents {
    /// An area of `total` pages, all free.
    pub fn new(total: u64) -> Self {
        let mut free = BTreeMap::new();
        if total > 0 {
            free.insert(0, total);
        }
        Extents { total, free, free_pages: total }
    }

    pub fn total(&self) -> u64 {
        self.total
    }

    pub fn free_pages(&self) -> u64 {
        self.free_pages
    }

    pub fn used_pages(&self) -> u64 {
        self.total - self.free_pages
    }

    pub fn fragmentation(&self) -> Fragmentation {
        Fragmentation { free_pages: self.free_pages, free_extents: self.free.len(), largest_free: self.largest_free() }
    }

    /// The longest free run.
    pub fn largest_free(&self) -> u64 {
        self.free.values().copied().max().unwrap_or(0)
    }

    /// The free runs in order.
    pub fn free_runs(&self) -> impl Iterator<Item = Extent> + '_ {
        self.free.iter().map(|(&page, &pages)| Extent { page, pages })
    }

    /// Takes `pages` pages from the smallest free run that holds them (the lowest such run on a tie): `None` if no
    /// run is long enough (or `pages` is 0).
    pub fn alloc(&mut self, pages: u64) -> Option<Extent> {
        if pages == 0 {
            return None;
        }
        let (&page, &len) = self.free.iter().filter(|&(_, &len)| len >= pages).min_by_key(|&(&p, &len)| (len, p))?;
        self.free.remove(&page);
        if len > pages {
            self.free.insert(page + pages, len - pages);
        }
        self.free_pages -= pages;
        Some(Extent { page, pages })
    }

    /// Marks `e` used (recovery: a live table's extent). It must lie in the area inside one free run.
    pub fn reserve(&mut self, e: Extent) -> Result<(), ExtentError> {
        if e.pages == 0 || e.page.checked_add(e.pages).is_none_or(|end| end > self.total) {
            return Err(ExtentError::Range);
        }
        let (&page, &len) = self.free.range(..=e.page).next_back().ok_or(ExtentError::Overlap)?;
        if page + len < e.end() {
            return Err(ExtentError::Overlap);
        }
        self.free.remove(&page);
        if e.page > page {
            self.free.insert(page, e.page - page);
        }
        if page + len > e.end() {
            self.free.insert(e.end(), page + len - e.end());
        }
        self.free_pages -= e.pages;
        Ok(())
    }

    /// Gives `e` back (it must be in use: no page of it free), merging it with free neighbours.
    pub fn free(&mut self, e: Extent) -> Result<(), ExtentError> {
        if e.pages == 0 || e.page.checked_add(e.pages).is_none_or(|end| end > self.total) {
            return Err(ExtentError::Range);
        }
        let before = self.free.range(..e.end()).next_back().map(|(&p, &l)| (p, l));
        if before.is_some_and(|(p, l)| p + l > e.page) {
            return Err(ExtentError::Overlap);
        }
        let (mut page, mut pages) = (e.page, e.pages);
        if let Some((p, l)) = before.filter(|&(p, l)| p + l == e.page) {
            self.free.remove(&p);
            page = p;
            pages += l;
        }
        if let Some(l) = self.free.remove(&e.end()) {
            pages += l;
        }
        self.free.insert(page, pages);
        self.free_pages += e.pages;
        Ok(())
    }

    /// Gives back the pages of `e` past its first `keep` (a table shorter than the extent it was given).
    pub fn shrink(&mut self, e: Extent, keep: u64) -> Result<Extent, ExtentError> {
        if keep > e.pages {
            return Err(ExtentError::Range);
        }
        if keep < e.pages {
            self.free(Extent { page: e.page + keep, pages: e.pages - keep })?;
        }
        Ok(Extent { page: e.page, pages: keep })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::vec::Vec;

    fn x(page: u64, pages: u64) -> Extent {
        Extent { page, pages }
    }

    #[test]
    fn best_fit_split_and_coalesce() {
        let mut a = Extents::new(100);
        assert_eq!(a.alloc(0), None);
        let e1 = a.alloc(10).unwrap();
        let e2 = a.alloc(20).unwrap();
        let e3 = a.alloc(5).unwrap();
        assert_eq!((e1, e2, e3), (x(0, 10), x(10, 20), x(30, 5)));
        assert_eq!(a.free_pages(), 65);
        a.free(e2).unwrap();
        assert_eq!(a.fragmentation(), Fragmentation { free_pages: 85, free_extents: 2, largest_free: 65 });
        assert_eq!(a.fragmentation().per_mille(), 20 * 1000 / 85);
        // Best fit: 15 pages go into the 20-page hole, not the 65-page tail.
        assert_eq!(a.alloc(15), Some(x(10, 15)));
        assert_eq!(a.free(x(10, 15)), Ok(()));
        assert_eq!(a.free(x(10, 1)), Err(ExtentError::Overlap), "double free");
        assert_eq!(a.free(x(29, 2)), Err(ExtentError::Overlap), "partly free");
        a.free(e1).unwrap();
        a.free(e3).unwrap();
        assert_eq!(a.free_runs().collect::<Vec<_>>(), [x(0, 100)]);
        assert_eq!(a.alloc(101), None);
        assert_eq!(a.alloc(100), Some(x(0, 100)));
        assert_eq!(a.alloc(1), None);
        assert_eq!(a.fragmentation(), Fragmentation::default());
        assert_eq!(a.free(x(99, 2)), Err(ExtentError::Range));
        assert_eq!(a.free(x(u64::MAX, 2)), Err(ExtentError::Range));
    }

    #[test]
    fn reserve_and_shrink() {
        let mut a = Extents::new(50);
        a.reserve(x(10, 5)).unwrap();
        a.reserve(x(0, 3)).unwrap();
        a.reserve(x(47, 3)).unwrap();
        assert_eq!(a.reserve(x(12, 1)), Err(ExtentError::Overlap));
        assert_eq!(a.reserve(x(2, 2)), Err(ExtentError::Overlap));
        assert_eq!(a.reserve(x(46, 2)), Err(ExtentError::Overlap));
        assert_eq!(a.reserve(x(48, 5)), Err(ExtentError::Range));
        assert_eq!(a.reserve(x(5, 0)), Err(ExtentError::Range));
        assert_eq!(a.free_runs().collect::<Vec<_>>(), [x(3, 7), x(15, 32)]);
        let e = a.alloc(30).unwrap();
        assert_eq!(e, x(15, 30));
        assert_eq!(a.shrink(e, 31), Err(ExtentError::Range));
        assert_eq!(a.shrink(e, 4), Ok(x(15, 4)));
        assert_eq!(a.free_runs().collect::<Vec<_>>(), [x(3, 7), x(19, 28)]);
        assert_eq!(a.shrink(x(15, 4), 4), Ok(x(15, 4)));
        assert_eq!(a.used_pages(), 3 + 5 + 3 + 4);
    }
}
