//! Thin adapter over [`nucleo_matcher`] so the matching configuration
//! (smart case, unicode normalization, multi-term patterns) lives in one place.

use std::cell::RefCell;

use nucleo_matcher::pattern::{CaseMatching, Normalization, Pattern};
use nucleo_matcher::{Config, Matcher, Utf32Str};

thread_local! {
    /// Reused per thread: `Matcher` owns sizeable scratch buffers.
    static MATCHER: RefCell<Matcher> = RefCell::new(Matcher::new(Config::DEFAULT));
}

/// Parse `query` with the crate-wide matching options.
fn pattern(query: &str) -> Pattern {
    Pattern::parse(query, CaseMatching::Smart, Normalization::Smart)
}

/// Run `f` with the thread-local matcher and `candidate` as a `Utf32Str`.
fn with_haystack<T>(candidate: &str, f: impl FnOnce(&mut Matcher, Utf32Str<'_>) -> T) -> T {
    let mut buf = Vec::new();
    let haystack = Utf32Str::new(candidate, &mut buf);
    MATCHER.with_borrow_mut(|matcher| f(matcher, haystack))
}

/// Score `candidate` against `query` using `nucleo_matcher::pattern::Pattern`
/// (`CaseMatching::Smart`, `Normalization::Smart`; whitespace-separated terms
/// must all match, and nucleo's `^`, `$`, `'`, `!` operators are honoured).
/// `None` = no match. An empty/whitespace query matches with score 0.
/// Higher is better.
pub fn score(query: &str, candidate: &str) -> Option<u32> {
    let pattern = pattern(query);
    if pattern.atoms.is_empty() {
        return Some(0);
    }
    with_haystack(candidate, |matcher, haystack| {
        pattern.score(haystack, matcher)
    })
}

/// Sorted, de-duplicated *char* indices of `candidate` matched by `query`
/// (via `Pattern::indices`), for highlighting. `None` if no match; empty
/// query → `Some(vec![])`.
pub fn match_indices(query: &str, candidate: &str) -> Option<Vec<u32>> {
    let pattern = pattern(query);
    if pattern.atoms.is_empty() {
        return Some(Vec::new());
    }
    let mut indices = Vec::new();
    with_haystack(candidate, |matcher, haystack| {
        pattern.indices(haystack, matcher, &mut indices)
    })?;
    indices.sort_unstable();
    indices.dedup();
    Some(indices)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_query_matches_everything() {
        assert_eq!(score("", "anything"), Some(0));
        assert_eq!(score("   ", ""), Some(0));
        assert_eq!(match_indices("", "abc"), Some(vec![]));
        assert_eq!(match_indices("  ", "abc"), Some(vec![]));
    }

    #[test]
    fn fuzzy_subsequence_matches() {
        assert!(score("flg", "feature/login").is_some());
        assert!(score("xyz", "feature/login").is_none());
        assert_eq!(match_indices("xyz", "feature/login"), None);
    }

    #[test]
    fn smart_case() {
        assert!(score("login", "Feature/LOGIN").is_some());
        assert!(score("Login", "feature/login").is_none());
        assert!(score("Login", "feature/Login").is_some());
    }

    #[test]
    fn all_terms_must_match() {
        assert!(score("feat login", "feature/login").is_some());
        assert!(score("feat logout", "feature/login").is_none());
    }

    #[test]
    fn operators_are_honoured() {
        assert!(score("^feat", "feature/x").is_some());
        assert!(score("^login", "feature/login").is_none());
        assert!(score("login$", "feature/login").is_some());
        assert!(score("!wip", "feature/login").is_some());
        assert!(score("!login", "feature/login").is_none());
        assert!(score("'gin", "feature/login").is_some());
        assert!(score("'fl", "feature/login").is_none());
    }

    #[test]
    fn better_matches_score_higher() {
        let exact = score("login", "login").unwrap();
        let scattered = score("login", "l_o_g_i_n").unwrap();
        assert!(exact > scattered);
    }

    #[test]
    fn indices_are_char_based_sorted_and_unique() {
        assert_eq!(match_indices("abc", "abc"), Some(vec![0, 1, 2]));
        // Multi-byte chars before the match: indices count chars, not bytes.
        assert_eq!(match_indices("ab", "ééab"), Some(vec![2, 3]));
        // Overlapping terms are de-duplicated.
        assert_eq!(match_indices("ab ab", "ab"), Some(vec![0, 1]));
        let idx = match_indices("lo fe", "feature/login").unwrap();
        assert!(idx.windows(2).all(|w| w[0] < w[1]), "{idx:?}");
    }

    #[test]
    fn normalization_matches_accents() {
        assert!(score("cafe", "café").is_some());
    }
}
