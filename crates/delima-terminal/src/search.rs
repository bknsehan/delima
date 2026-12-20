//! Viewport search: matching, highlighting and next/previous navigation.
//!
//! Case-insensitive by default; the match list is computed from the visible
//! text so the renderer can highlight exactly what the user sees.

/// One match, in viewport cell coordinates.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Match {
    /// Row inside the viewport.
    pub row: usize,
    /// First cell of the match.
    pub start: usize,
    /// One past the last cell of the match.
    pub end: usize,
}

/// Search state: the query, its matches and the current one.
#[derive(Clone, Debug, Default)]
pub struct SearchState {
    query: String,
    matches: Vec<Match>,
    current: Option<usize>,
    open: bool,
}

impl SearchState {
    /// Opens the search bar.
    pub fn open(&mut self) {
        self.open = true;
    }

    /// Closes the bar and forgets the matches.
    pub fn close(&mut self) {
        self.open = false;
        self.query.clear();
        self.matches.clear();
        self.current = None;
    }

    /// Whether the bar is showing.
    #[must_use]
    pub fn is_open(&self) -> bool {
        self.open
    }

    /// The current query.
    #[must_use]
    pub fn query(&self) -> &str {
        &self.query
    }

    /// Every match in the current viewport.
    #[must_use]
    pub fn matches(&self) -> &[Match] {
        &self.matches
    }

    /// The highlighted match.
    #[must_use]
    pub fn current(&self) -> Option<Match> {
        self.current
            .and_then(|index| self.matches.get(index))
            .copied()
    }

    /// Index of the highlighted match.
    #[must_use]
    pub fn current_index(&self) -> Option<usize> {
        self.current
    }

    /// Replaces the query and recomputes the matches.
    ///
    /// The first match is selected, so typing highlights immediately.
    pub fn set_query(&mut self, query: &str, lines: &[String]) {
        self.query.clear();
        self.query.push_str(query);
        self.refresh(lines);
    }

    /// Recomputes matches against new viewport content.
    ///
    /// The selected match is kept by position, not index, so output scrolling
    /// by does not make the highlight jump.
    pub fn refresh(&mut self, lines: &[String]) {
        let previous = self.current().map(|m| (m.row, m.start));
        self.matches = find_matches(&self.query, lines);
        self.current = if self.matches.is_empty() {
            None
        } else if let Some((row, start)) = previous {
            self.matches
                .iter()
                .position(|m| m.row == row && m.start == start)
                .or(Some(0))
        } else {
            Some(0)
        };
    }

    /// Selects the next match, wrapping.
    pub fn next_match(&mut self) -> Option<Match> {
        if self.matches.is_empty() {
            return None;
        }
        let index = self
            .current
            .map_or(0, |index| (index + 1) % self.matches.len());
        self.current = Some(index);
        self.current()
    }

    /// Selects the previous match, wrapping.
    pub fn previous_match(&mut self) -> Option<Match> {
        if self.matches.is_empty() {
            return None;
        }
        let index = self.current.map_or(0, |index| {
            (index + self.matches.len() - 1) % self.matches.len()
        });
        self.current = Some(index);
        self.current()
    }

    /// Summary for the search bar (`3/17`).
    #[must_use]
    pub fn summary(&self) -> String {
        match (self.current, self.matches.len()) {
            (Some(index), total) if total > 0 => format!("{}/{}", index + 1, total),
            _ => String::new(),
        }
    }
}

/// Case-insensitive, non-overlapping matches of `query` in `lines`.
///
/// Matching is done per character column so the highlight lines up with the
/// grid even when the text holds wide characters.
#[must_use]
pub fn find_matches(query: &str, lines: &[String]) -> Vec<Match> {
    let needle: Vec<char> = query.chars().flat_map(char::to_lowercase).collect();
    if needle.is_empty() {
        return Vec::new();
    }
    let mut matches = Vec::new();
    for (row, line) in lines.iter().enumerate() {
        let haystack: Vec<char> = line.chars().flat_map(char::to_lowercase).collect();
        if haystack.len() < needle.len() {
            continue;
        }
        let mut start = 0;
        while start + needle.len() <= haystack.len() {
            if haystack[start..start + needle.len()] == needle[..] {
                matches.push(Match {
                    row,
                    start,
                    end: start + needle.len(),
                });
                start += needle.len();
            } else {
                start += 1;
            }
        }
    }
    matches
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines() -> Vec<String> {
        vec![
            "cargo build --release".to_owned(),
            "Cargo test".to_owned(),
            "nothing here".to_owned(),
        ]
    }

    #[test]
    fn matching_is_case_insensitive() {
        let found = find_matches("cargo", &lines());
        assert_eq!(
            found,
            vec![
                Match {
                    row: 0,
                    start: 0,
                    end: 5
                },
                Match {
                    row: 1,
                    start: 0,
                    end: 5
                },
            ]
        );
    }

    #[test]
    fn matching_reports_every_occurrence_per_line() {
        let lines = vec!["ab ab ab".to_owned()];
        let found = find_matches("ab", &lines);
        assert_eq!(found.len(), 3);
        assert_eq!(found[2].start, 6);
    }

    #[test]
    fn empty_query_matches_nothing() {
        assert!(find_matches("", &lines()).is_empty());
    }

    #[test]
    fn navigation_wraps_in_both_directions() {
        let mut state = SearchState::default();
        state.open();
        state.set_query("cargo", &lines());
        assert_eq!(state.current_index(), Some(0));
        assert_eq!(state.summary(), "1/2");
        assert_eq!(state.next_match().map(|m| m.row), Some(1));
        assert_eq!(state.summary(), "2/2");
        assert_eq!(state.next_match().map(|m| m.row), Some(0));
        assert_eq!(state.previous_match().map(|m| m.row), Some(1));
    }

    #[test]
    fn closing_clears_state() {
        let mut state = SearchState::default();
        state.open();
        state.set_query("cargo", &lines());
        state.close();
        assert!(!state.is_open());
        assert!(state.query().is_empty());
        assert!(state.matches().is_empty());
        assert!(state.current().is_none());
    }

    #[test]
    fn refresh_keeps_the_selected_match() {
        let mut state = SearchState::default();
        state.open();
        state.set_query("cargo", &lines());
        state.next_match();
        let selected = state.current();
        state.refresh(&lines());
        assert_eq!(state.current(), selected);
    }
}
