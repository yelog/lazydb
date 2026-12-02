use std::{convert::TryFrom, ops::RangeInclusive};

#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
pub enum PageSize {
    Ten,
    OneHundred,
    TwoHundredFifty,
    #[default]
    FiveHundred,
    OneThousand,
}

impl PageSize {
    pub const ALL: [Self; 5] = [
        Self::Ten,
        Self::OneHundred,
        Self::TwoHundredFifty,
        Self::FiveHundred,
        Self::OneThousand,
    ];

    pub const fn get(self) -> usize {
        match self {
            Self::Ten => 10,
            Self::OneHundred => 100,
            Self::TwoHundredFifty => 250,
            Self::FiveHundred => 500,
            Self::OneThousand => 1000,
        }
    }

    pub const fn lookahead_limit(self) -> usize {
        self.get() + 1
    }

    pub const fn as_u64(self) -> u64 {
        self.get() as u64
    }
}

impl TryFrom<usize> for PageSize {
    type Error = ();

    fn try_from(value: usize) -> Result<Self, Self::Error> {
        match value {
            10 => Ok(Self::Ten),
            100 => Ok(Self::OneHundred),
            250 => Ok(Self::TwoHundredFifty),
            500 => Ok(Self::FiveHundred),
            1000 => Ok(Self::OneThousand),
            _ => Err(()),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct PageRequest {
    pub size: PageSize,
    pub offset: u64,
    pub resolve_total: bool,
}

impl PageRequest {
    pub const fn first(size: PageSize) -> Self {
        Self::at(size, 0)
    }

    pub const fn at(size: PageSize, offset: u64) -> Self {
        Self {
            size,
            offset,
            resolve_total: false,
        }
    }

    pub const fn last(size: PageSize, total_hint: u64) -> Self {
        Self {
            size,
            offset: ResultPagination::last_offset(size, total_hint),
            resolve_total: true,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TotalRows {
    LowerBound(u64),
    Exact(u64),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ResultPagination {
    pub page_size: PageSize,
    pub offset: u64,
    pub visible_rows: usize,
    pub has_next: bool,
    pub total: TotalRows,
}

impl ResultPagination {
    pub fn from_page(request: PageRequest, fetched_rows: usize) -> Self {
        let page_size = request.size.get();
        let visible_rows = fetched_rows.min(page_size);
        let has_next = fetched_rows > page_size;
        let total = if has_next {
            TotalRows::LowerBound(
                request
                    .offset
                    .saturating_add(page_size as u64)
                    .saturating_add(1),
            )
        } else {
            TotalRows::Exact(request.offset.saturating_add(visible_rows as u64))
        };
        Self {
            page_size: request.size,
            offset: request.offset,
            visible_rows,
            has_next,
            total,
        }
    }

    /// The SQL wrapper fetches one extra row. A byte budget can end the
    /// visible prefix earlier, so its end, not the requested size, is the
    /// offset to resume from.
    pub(crate) fn from_query(
        request: PageRequest,
        outcome: &mut crate::db::query::QueryOutcome,
        total: Option<u64>,
    ) -> Self {
        let fetched = outcome.stats.fetched_row_count;
        let truncated = outcome.stats.truncated;
        let mut page = Self::from_page(request, fetched);
        if let Some(set) = outcome.result_sets.first_mut() {
            set.rows.truncate(request.size.get());
        }
        outcome.stats.row_count = outcome.result_sets.iter().map(|set| set.rows.len()).sum();
        page.visible_rows = outcome.stats.row_count;
        // A full visible page still has a successor when the driver knows
        // there are more rows but stopped before reading the lookahead.
        outcome.stats.truncated = truncated && page.visible_rows < request.size.get();
        let end = request.offset.saturating_add(page.visible_rows as u64);
        if let Some(total) = total {
            page.total = TotalRows::Exact(total);
            let consumed_end = if page.visible_rows == 0 && truncated {
                request.offset.saturating_add(1)
            } else {
                end
            };
            page.has_next = consumed_end < total;
        } else if truncated {
            page.has_next = true;
            page.total = TotalRows::LowerBound(
                request
                    .offset
                    .saturating_add(fetched.max(page.visible_rows.saturating_add(1)) as u64),
            );
        }
        page
    }

    pub(crate) fn retain_known_total(&mut self, previous: TotalRows) {
        if let (TotalRows::LowerBound(minimum), TotalRows::Exact(total)) = (self.total, previous)
            && total >= minimum
        {
            self.total = TotalRows::Exact(total);
            self.has_next = self.offset.saturating_add(self.visible_rows.max(1) as u64) < total;
        }
    }

    pub const fn last_offset(page_size: PageSize, total: u64) -> u64 {
        if total == 0 {
            0
        } else {
            (total - 1) / page_size.as_u64() * page_size.as_u64()
        }
    }

    pub fn range(&self) -> Option<RangeInclusive<u64>> {
        if self.visible_rows == 0 {
            return None;
        }
        let start = self.offset.checked_add(1)?;
        let end = self.offset.checked_add(self.visible_rows as u64)?;
        Some(start..=end)
    }

    pub fn first_request(&self) -> Option<PageRequest> {
        (self.offset > 0).then(|| PageRequest::first(self.page_size))
    }

    pub fn previous_request(&self) -> Option<PageRequest> {
        (self.offset > 0).then(|| {
            PageRequest::at(
                self.page_size,
                self.offset.saturating_sub(self.page_size.as_u64()),
            )
        })
    }

    pub fn next_request(&self) -> Option<PageRequest> {
        self.has_next
            .then(|| self.offset.checked_add(self.visible_rows.max(1) as u64))
            .flatten()
            .map(|offset| PageRequest::at(self.page_size, offset))
    }

    pub fn last_request(&self) -> Option<PageRequest> {
        match self.total {
            TotalRows::Exact(total) => {
                let offset = Self::last_offset(self.page_size, total);
                if self.has_next && self.offset >= offset {
                    // The nominal last page can itself exceed the byte budget.
                    let last_row = total.saturating_sub(1);
                    return (last_row > self.offset)
                        .then(|| PageRequest::at(self.page_size, last_row));
                }
                (self.offset < offset).then(|| PageRequest::last(self.page_size, total))
            }
            TotalRows::LowerBound(_) => self.has_next.then(|| PageRequest::last(self.page_size, 0)),
        }
    }
}

/// Only short pages need a saved predecessor. Normal pages use size-based
/// navigation without retaining one entry per page.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ShortPageOffsets(std::collections::BTreeMap<u64, u64>);

impl ShortPageOffsets {
    pub(crate) fn record(&mut self, page: ResultPagination) {
        if page.offset == 0 {
            self.0.clear();
        }
        if let Some(next) = page.next_request() {
            if page.visible_rows < page.page_size.get() {
                self.0.insert(next.offset, page.offset);
            } else {
                self.0.remove(&next.offset);
            }
        }
    }

    pub(crate) fn previous(&self, page: ResultPagination) -> Option<PageRequest> {
        self.0
            .get(&page.offset)
            .map(|offset| PageRequest::at(page.page_size, *offset))
            .or_else(|| page.previous_request())
    }
}

#[cfg(test)]
mod tests {
    use super::{PageRequest, PageSize, ResultPagination, TotalRows};

    #[test]
    fn page_sizes_are_closed_and_convertible() {
        assert_eq!(
            PageSize::ALL,
            [
                PageSize::Ten,
                PageSize::OneHundred,
                PageSize::TwoHundredFifty,
                PageSize::FiveHundred,
                PageSize::OneThousand,
            ]
        );
        assert_eq!(PageSize::default().get(), 500);
        assert_eq!(PageSize::OneThousand.lookahead_limit(), 1001);

        for size in PageSize::ALL {
            assert_eq!(PageSize::try_from(size.get()), Ok(size));
        }
        assert!(PageSize::try_from(0).is_err());
        assert!(PageSize::try_from(11).is_err());
        assert!(PageSize::try_from(1001).is_err());
        assert!(PageSize::try_from(usize::MAX).is_err());
    }

    #[test]
    fn pagination_is_derived_from_visible_rows_and_probe() {
        let first = ResultPagination::from_page(PageRequest::first(PageSize::FiveHundred), 501);
        assert_eq!(first.visible_rows, 500);
        assert!(first.has_next);
        assert_eq!(first.total, TotalRows::LowerBound(501));
        assert_eq!(first.range(), Some(1..=500));

        let last = ResultPagination::from_page(PageRequest::at(PageSize::FiveHundred, 1000), 234);
        assert_eq!(last.visible_rows, 234);
        assert!(!last.has_next);
        assert_eq!(last.total, TotalRows::Exact(1234));
        assert_eq!(last.range(), Some(1001..=1234));

        let empty = ResultPagination::from_page(PageRequest::first(PageSize::FiveHundred), 0);
        assert_eq!(empty.total, TotalRows::Exact(0));
        assert_eq!(empty.range(), None);
    }

    #[test]
    fn byte_limited_pages_resume_at_the_first_unseen_row() {
        use super::ShortPageOffsets;
        use crate::db::query::{QueryOutcome, QueryStats, ResultSet};

        let mut offsets = ShortPageOffsets::default();
        let mut request = PageRequest::first(PageSize::Ten);
        for start in [0, 3, 6] {
            assert_eq!(request.offset, start);
            let mut outcome = QueryOutcome {
                result_sets: vec![ResultSet {
                    rows: vec![vec![]; 3],
                    ..ResultSet::default()
                }],
                stats: QueryStats::new(Default::default(), Default::default(), 3),
            };
            outcome.stats.fetched_row_count = 8;
            outcome.stats.truncated = true;
            let page = ResultPagination::from_query(request, &mut outcome, None);
            offsets.record(page);
            if start != 0 {
                assert_eq!(offsets.previous(page).unwrap().offset, start - 3);
            }
            assert_eq!(page.range(), Some(start + 1..=start + 3));
            assert_eq!(page.total, TotalRows::LowerBound(start + 8));
            request = page.next_request().unwrap();
        }
    }

    #[test]
    fn full_pages_keep_the_next_link_when_only_the_lookahead_exceeds_the_budget() {
        use crate::db::query::{QueryOutcome, QueryStats, ResultSet};

        let request = PageRequest::at(PageSize::Ten, 20);
        // A driver can stop before fetching the lookahead (at a response
        // boundary), or after fetching it but before retaining it.
        for fetched in [10, 11] {
            let mut outcome = QueryOutcome {
                result_sets: vec![ResultSet {
                    rows: vec![vec![]; 10],
                    ..ResultSet::default()
                }],
                stats: QueryStats::new(Default::default(), Default::default(), 10),
            };
            outcome.stats.fetched_row_count = fetched;
            outcome.stats.truncated = true;

            let page = ResultPagination::from_query(request, &mut outcome, None);

            assert!(!outcome.stats.truncated);
            assert_eq!(page.total, TotalRows::LowerBound(31));
            assert_eq!(
                page.next_request(),
                Some(PageRequest::at(PageSize::Ten, 30))
            );
        }
    }

    #[test]
    fn an_oversized_row_remains_identifiable_and_does_not_block_navigation() {
        use crate::db::query::{QueryOutcome, QueryStats, ResultSet};

        let mut outcome = QueryOutcome {
            result_sets: vec![ResultSet::default()],
            stats: QueryStats::new(Default::default(), Default::default(), 0),
        };
        outcome.stats.truncated = true;
        outcome.stats.fetched_row_count = 1;
        let request = PageRequest::at(PageSize::Ten, 18);
        let page = ResultPagination::from_query(request, &mut outcome, Some(20));
        assert_eq!(outcome.stats.row_count, 0);
        assert_eq!(page.next_request().unwrap().offset, 19);
        assert_eq!(page.last_request().unwrap().offset, 19);
        let last =
            ResultPagination::from_query(page.next_request().unwrap(), &mut outcome, Some(20));
        assert!(!last.has_next);
    }

    #[test]
    fn last_offset_starts_the_page_containing_the_final_row() {
        let size = PageSize::FiveHundred;
        assert_eq!(ResultPagination::last_offset(size, 0), 0);
        assert_eq!(ResultPagination::last_offset(size, 1), 0);
        assert_eq!(ResultPagination::last_offset(size, 500), 0);
        assert_eq!(ResultPagination::last_offset(size, 501), 500);
        assert_eq!(ResultPagination::last_offset(size, 1000), 500);
        assert_eq!(ResultPagination::last_offset(size, 1001), 1000);
    }

    #[test]
    fn navigation_requests_are_safe_and_only_enabled_when_valid() {
        let first = ResultPagination::from_page(PageRequest::first(PageSize::FiveHundred), 501);
        assert_eq!(first.first_request(), None);
        assert_eq!(first.previous_request(), None);
        assert_eq!(
            first.next_request(),
            Some(PageRequest::at(PageSize::FiveHundred, 500))
        );
        assert_eq!(
            first.last_request(),
            Some(PageRequest::last(PageSize::FiveHundred, 0))
        );

        let last = ResultPagination::from_page(PageRequest::at(PageSize::FiveHundred, 1000), 234);
        assert_eq!(
            last.first_request(),
            Some(PageRequest::first(PageSize::FiveHundred))
        );
        assert_eq!(
            last.previous_request(),
            Some(PageRequest::at(PageSize::FiveHundred, 500))
        );
        assert_eq!(last.next_request(), None);
        assert_eq!(last.last_request(), None);

        let middle = ResultPagination::from_page(PageRequest::at(PageSize::FiveHundred, 500), 500);
        assert_eq!(middle.last_request(), None);

        let overflow =
            ResultPagination::from_page(PageRequest::at(PageSize::OneThousand, u64::MAX), 1001);
        assert_eq!(overflow.range(), None);
        assert_eq!(overflow.next_request(), None);
        assert_eq!(overflow.total, TotalRows::LowerBound(u64::MAX));
    }

    #[test]
    fn explicit_last_requests_resolve_the_exact_total() {
        assert_eq!(
            PageRequest::last(PageSize::FiveHundred, 1001),
            PageRequest {
                size: PageSize::FiveHundred,
                offset: 1000,
                resolve_total: true,
            }
        );
    }
}
