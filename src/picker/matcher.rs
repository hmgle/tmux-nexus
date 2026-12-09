use nucleo_matcher::{
    pattern::{CaseMatching, Normalization, Pattern},
    Config as MatcherConfig, Matcher, Utf32Str,
};
use rayon::prelude::*;

const PARALLEL_THRESHOLD: usize = 4096;

#[derive(Clone, Debug)]
pub struct PickerItem {
    pub index: usize,
    pub display: String,
    pub search_text: String,
}

impl PickerItem {
    pub fn new(index: usize, display: impl Into<String>) -> Self {
        let display = sanitize_single_line(&display.into());
        Self {
            index,
            search_text: display.clone(),
            display,
        }
    }
}

pub fn sanitize_single_line(value: &str) -> String {
    value
        .chars()
        .map(|ch| {
            if ch == '\t' || ch.is_control() {
                ' '
            } else {
                ch
            }
        })
        .collect()
}

pub struct FuzzyEngine {
    matcher: Matcher,
    pattern: Pattern,
    scratch: Vec<char>,
}

impl FuzzyEngine {
    pub fn new() -> Self {
        Self {
            matcher: Matcher::new(MatcherConfig::DEFAULT),
            pattern: Pattern::default(),
            scratch: Vec::with_capacity(256),
        }
    }

    pub fn filter(&mut self, query: &str, items: &[PickerItem]) -> Vec<usize> {
        let trimmed = query.trim();
        if trimmed.is_empty() {
            self.pattern = Pattern::default();
            return (0..items.len()).collect();
        }

        self.pattern = Pattern::parse(trimmed, CaseMatching::Smart, Normalization::Smart);
        let pattern = &self.pattern;

        let mut scored: Vec<(u32, usize)> = if items.len() >= PARALLEL_THRESHOLD {
            items
                .par_iter()
                .enumerate()
                .map_init(
                    || {
                        (
                            Matcher::new(MatcherConfig::DEFAULT),
                            Vec::with_capacity(256),
                        )
                    },
                    |(matcher, buf), (pos, item)| {
                        buf.clear();
                        let haystack = Utf32Str::new(&item.search_text, buf);
                        pattern.score(haystack, matcher).map(|score| (score, pos))
                    },
                )
                .flatten()
                .collect()
        } else {
            let mut out = Vec::with_capacity(items.len().min(512));
            for (pos, item) in items.iter().enumerate() {
                self.scratch.clear();
                let haystack = Utf32Str::new(&item.search_text, &mut self.scratch);
                if let Some(score) = pattern.score(haystack, &mut self.matcher) {
                    out.push((score, pos));
                }
            }
            out
        };

        // Highest score first; ties broken by original index (--tiebreak=index).
        scored.sort_unstable_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        scored.into_iter().map(|(_, pos)| pos).collect()
    }

    /// Compute character indices to highlight for a single visible row.
    pub fn highlight_indices(&mut self, query: &str, text: &str, out: &mut Vec<u32>) {
        out.clear();
        if query.trim().is_empty() {
            return;
        }
        self.scratch.clear();
        let haystack = Utf32Str::new(text, &mut self.scratch);
        let _ = self.pattern.indices(haystack, &mut self.matcher, out);
        out.sort_unstable();
        out.dedup();
    }
}

#[cfg(test)]
mod tests {
    use super::{FuzzyEngine, PickerItem};

    #[test]
    fn filters_and_ranks_with_index_tiebreak() {
        let items = vec![
            PickerItem::new(0, "alpha-service [zsh]"),
            PickerItem::new(1, "beta-worker [vim]"),
            PickerItem::new(2, "alpha-worker [zsh]"),
        ];
        let mut engine = FuzzyEngine::new();
        assert_eq!(engine.filter("", &items), vec![0, 1, 2]);
        assert_eq!(engine.filter("alpha zsh", &items), vec![0, 2]);
        assert_eq!(engine.filter("worker !beta", &items), vec![2]);

        let mut indices = Vec::new();
        engine.highlight_indices("worker !beta", &items[2].display, &mut indices);
        assert!(!indices.is_empty());
    }

    #[test]
    fn handles_unicode_and_smart_case() {
        let items = vec![
            PickerItem::new(0, "main:0.0 你好世界 Alpha"),
            PickerItem::new(1, "main:0.1 alpha"),
        ];
        let mut engine = FuzzyEngine::new();
        assert_eq!(engine.filter("你好", &items), vec![0]);
        assert_eq!(engine.filter("Alpha", &items), vec![0]);
        assert_eq!(engine.filter("alpha", &items), vec![0, 1]);
    }
}
