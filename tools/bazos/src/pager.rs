use std::collections::HashSet;

use crate::model::{Listing, SearchPage};
use crate::query::OFFSET_STEP;

/// Walks result pages by the window each page reports for itself: bazos changes its page size
/// (20, later 40), and stepping by a fixed size re-fetches listings or skips them.
pub struct Pager {
    cursor: u64,
    limit: usize,
    exclude_top: bool,
    seen: HashSet<u64>,
    pub listings: Vec<Listing>,
    pub total: u64,
}

pub fn page_offset(position: u64) -> u64 {
    position / OFFSET_STEP * OFFSET_STEP
}

impl Pager {
    pub fn new(offset: u64, limit: u64, exclude_top: bool) -> Self {
        Self {
            cursor: offset,
            limit: usize::try_from(limit).unwrap_or(usize::MAX),
            exclude_top,
            seen: HashSet::new(),
            listings: Vec::new(),
            total: 0,
        }
    }

    pub fn next_offset(&self) -> u64 {
        page_offset(self.cursor)
    }

    /// Returns whether another page is needed.
    pub fn accept(&mut self, page: SearchPage) -> Result<bool, String> {
        if page.start > self.cursor {
            return Err(format!(
                "page starts at listing {} but listing {} was requested",
                page.start + 1,
                self.cursor + 1
            ));
        }
        self.total = page.total;
        let exhausted = page.listings.is_empty() || page.end >= page.total;
        let skip = usize::try_from(self.cursor - page.start).unwrap_or(usize::MAX);
        let remaining = self.limit - self.listings.len();
        let (exclude_top, seen) = (self.exclude_top, &mut self.seen);
        self.listings.extend(
            page.listings
                .into_iter()
                .skip(skip)
                .filter(|l| !(exclude_top && l.top))
                .filter(|l| seen.insert(l.id))
                .take(remaining),
        );
        if self.listings.len() >= self.limit || exhausted {
            return Ok(false);
        }
        if page.end <= self.cursor {
            return Err(format!("pagination did not advance past listing {}", self.cursor));
        }
        self.cursor = page.end;
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Price, PriceKind};

    fn listing(id: u64, top: bool) -> Listing {
        Listing {
            id,
            url: format!("https://mobil.bazos.sk/inzerat/{id}/x.php"),
            category: "mobil".into(),
            title: format!("ad {id}"),
            snippet: String::new(),
            price: Price { raw: "Dohodou".into(), kind: PriceKind::Negotiable, amount: None, currency: None },
            location: None,
            postal_code: None,
            views: None,
            date: None,
            top,
            thumbnail: None,
        }
    }

    fn page(start: u64, end: u64, total: u64) -> SearchPage {
        SearchPage { total, start, end, listings: (start..end.min(total)).map(|id| listing(id, false)).collect() }
    }

    fn ids(pager: &Pager) -> Vec<u64> {
        pager.listings.iter().map(|l| l.id).collect()
    }

    #[test]
    fn steps_by_the_reported_window_without_refetching() {
        let mut pager = Pager::new(0, 100, false);
        let mut requested = Vec::new();
        loop {
            let offset = pager.next_offset();
            requested.push(offset);
            if !pager.accept(page(offset, offset + 40, 1000)).unwrap() {
                break;
            }
        }
        assert_eq!(requested, [0, 40, 80]);
        assert_eq!(ids(&pager), (0..100).collect::<Vec<_>>());
        assert_eq!(pager.total, 1000);
    }

    #[test]
    fn offset_inside_a_page_skips_the_leading_listings() {
        let mut pager = Pager::new(50, 5, false);
        assert_eq!(pager.next_offset(), 40);
        assert!(!pager.accept(page(40, 80, 1000)).unwrap());
        assert_eq!(ids(&pager), [50, 51, 52, 53, 54]);
    }

    #[test]
    fn short_page_does_not_end_the_walk() {
        let mut pager = Pager::new(0, 60, false);
        let mut first = page(0, 40, 1000);
        first.listings.pop();
        assert!(pager.accept(first).unwrap());
        assert_eq!(pager.next_offset(), 40);
        assert!(!pager.accept(page(40, 80, 1000)).unwrap());
        assert_eq!(pager.listings.len(), 60);
    }

    #[test]
    fn stops_at_the_last_page_and_past_the_end() {
        let mut pager = Pager::new(0, 100, false);
        assert!(pager.accept(page(0, 40, 62)).unwrap());
        assert!(!pager.accept(page(40, 62, 62)).unwrap());
        assert_eq!(pager.listings.len(), 62);

        let mut pager = Pager::new(5000, 20, false);
        let past_end = SearchPage { total: 1062, start: 1102, end: 1102, listings: Vec::new() };
        assert!(!pager.accept(past_end).unwrap());
        assert!(pager.listings.is_empty());
        assert_eq!(pager.total, 1062);
    }

    #[test]
    fn drops_top_listings_and_repeats() {
        let mut pager = Pager::new(0, 10, true);
        let mut first = page(0, 40, 1000);
        first.listings[0].top = true;
        first.listings[1].top = true;
        let mut second = page(40, 80, 1000);
        second.listings[0] = listing(5, false);
        assert!(!pager.accept(first).unwrap());
        assert_eq!(ids(&pager), (2..12).collect::<Vec<_>>());

        let mut pager = Pager::new(0, 80, false);
        assert!(pager.accept(page(0, 40, 1000)).unwrap());
        assert!(pager.accept(second).unwrap());
        assert_eq!(pager.listings.len(), 79);
    }

    #[test]
    fn a_site_that_ignores_the_offset_is_an_error() {
        let mut pager = Pager::new(0, 100, false);
        assert!(pager.accept(page(0, 40, 1000)).unwrap());
        assert!(pager.accept(page(0, 40, 1000)).is_err());

        let mut pager = Pager::new(0, 100, false);
        assert!(pager.accept(page(40, 80, 1000)).is_err());
    }
}
