//! Bounded query caches: identical pages and candidate sets for monotone
//! query edits.
//!
//! A previous match set is reused only when every match of the new query is
//! provably a match of the previous one: same generation, mode, field and
//! case options, access filter and context, no explicit restriction and no
//! secondary score, and
//! - fuzzy: the trimmed new text starts with the trimmed previous text
//!   (the character subsequence and every ordered term extend),
//! - literal and prefix: the new text starts with the previous text.
//!
//! Word, exact and regex queries are never reused across text edits, since
//! extending them can create matches (new word boundaries, longer anchors).

use super::scan::Matched;
use super::{Access, SearchOptions, SearchPage, SearchQuery};
use crate::index::SignalIndex;
use crate::matcher::{Mode, Options};
use crate::sync::IndexGeneration;
use std::collections::VecDeque;

const PAGE_ENTRIES: usize = 16;
const CANDIDATE_ENTRIES: usize = 4;

/// Cache counters since engine creation or the last clear.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct CacheStatistics {
    pub page_hits: u64,
    pub candidate_hits: u64,
    pub misses: u64,
    pub evictions: u64,
    pub retained_bytes: usize,
    pub budget_bytes: usize,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct CacheKey {
    generation: IndexGeneration,
    annotations: Option<(IndexGeneration, usize)>,
    text: String,
    options: Options,
    access: Access,
    locals: bool,
    generic_arrays: bool,
    context: Option<u32>,
    offset: usize,
    limit: usize,
    around: Option<u64>,
    highlight: bool,
}

impl CacheKey {
    /// `None` for requests that must not be cached.
    pub(crate) fn new(
        index: &SignalIndex,
        request: &SearchQuery<'_>,
        options: &SearchOptions,
    ) -> Option<Self> {
        if request.only.is_some() || request.secondary.is_some() || !options.prefilter {
            return None;
        }
        Some(Self {
            generation: index.generation(),
            annotations: request
                .annotations
                .map(|a| (a.generation(), std::ptr::from_ref(a) as usize)),
            text: request.text.to_owned(),
            options: request.options.clone(),
            access: request.access,
            locals: request.locals,
            generic_arrays: request.generic_arrays,
            context: request.context.map(|c| c.0),
            offset: options.offset,
            limit: options.limit,
            around: options.around,
            highlight: options.highlight,
        })
    }

    fn same_scope(&self, other: &Self) -> bool {
        self.generation == other.generation
            && self.annotations == other.annotations
            && self.options == other.options
            && self.access == other.access
            && self.locals == other.locals
            && self.generic_arrays == other.generic_arrays
            && self.context == other.context
    }

    /// True if every match of `self` is a match of `previous`.
    fn narrows(&self, previous: &Self) -> bool {
        if !self.same_scope(previous) {
            return false;
        }
        match self.options.mode {
            Mode::Fuzzy => {
                let (new, old) = (self.text.trim(), previous.text.trim());
                !old.is_empty() && new.starts_with(old)
            }
            Mode::Literal | Mode::Prefix => {
                !previous.text.is_empty() && self.text.starts_with(&previous.text)
            }
            Mode::Word | Mode::Exact | Mode::Regex => false,
        }
    }
}

#[derive(Debug)]
pub(crate) struct QueryCache {
    pages: VecDeque<(CacheKey, SearchPage, usize)>,
    candidates: VecDeque<(CacheKey, std::sync::Arc<Matched>)>,
    budget: usize,
    stats: CacheStatistics,
}

fn page_bytes(page: &SearchPage) -> usize {
    page.results
        .iter()
        .map(|r| 96 + r.path.capacity() + r.evidence.capacity() + r.spans.capacity() * 16)
        .sum::<usize>()
        + 128
}

impl QueryCache {
    pub(crate) fn new(budget: usize) -> Self {
        Self {
            pages: VecDeque::new(),
            candidates: VecDeque::new(),
            budget,
            stats: CacheStatistics {
                budget_bytes: budget,
                ..CacheStatistics::default()
            },
        }
    }

    pub(crate) fn statistics(&self) -> CacheStatistics {
        CacheStatistics {
            retained_bytes: self.retained(),
            ..self.stats
        }
    }

    fn retained(&self) -> usize {
        self.pages.iter().map(|(_, _, b)| b).sum::<usize>()
            + self
                .candidates
                .iter()
                .map(|(_, m)| m.bytes())
                .sum::<usize>()
    }

    pub(crate) fn clear(&mut self) {
        self.pages.clear();
        self.candidates.clear();
        self.stats = CacheStatistics {
            budget_bytes: self.budget,
            ..CacheStatistics::default()
        };
    }

    pub(crate) fn page(&mut self, key: &CacheKey) -> Option<SearchPage> {
        let position = self.pages.iter().position(|(k, _, _)| k == key)?;
        let entry = self.pages.remove(position)?;
        let page = entry.1.clone();
        self.pages.push_front(entry);
        self.stats.page_hits += 1;
        Some(page)
    }

    /// The most recent candidate set the request narrows, if any.
    pub(crate) fn candidates(&mut self, key: &CacheKey) -> Option<std::sync::Arc<Matched>> {
        let found = self
            .candidates
            .iter()
            .find(|(previous, _)| key.narrows(previous))
            .map(|(_, matched)| std::sync::Arc::clone(matched));
        if found.is_some() {
            self.stats.candidate_hits += 1;
        } else {
            self.stats.misses += 1;
        }
        found
    }

    pub(crate) fn store(&mut self, key: CacheKey, matched: Option<Matched>, page: &SearchPage) {
        let bytes = page_bytes(page);
        if bytes <= self.budget / 4 {
            self.pages.push_front((key.clone(), page.clone(), bytes));
        }
        if let Some(matched) = matched.filter(|m| m.bytes() <= self.budget / 2) {
            self.candidates
                .retain(|(k, _)| !(k.text == key.text && k.same_scope(&key)));
            self.candidates
                .push_front((key, std::sync::Arc::new(matched)));
        }
        while self.pages.len() > PAGE_ENTRIES {
            self.pages.pop_back();
            self.stats.evictions += 1;
        }
        while self.candidates.len() > CANDIDATE_ENTRIES {
            self.candidates.pop_back();
            self.stats.evictions += 1;
        }
        while self.retained() > self.budget {
            if self.pages.pop_back().is_none() && self.candidates.pop_back().is_none() {
                break;
            }
            self.stats.evictions += 1;
        }
    }
}
