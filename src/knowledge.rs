//! Searches the C-130J manual.
//!
//! The PDF is converted to plain text once (`pdftotext -layout`). `pdftotext`
//! separates pages with a form-feed character (`\x0c`), so splitting on it gives
//! us one string per page and a free page number for citations.
//!
//! Search is a simple keyword scorer - no AI or embeddings. That is deliberately
//! basic: it is fast, has no dependencies, and Claude compensates by choosing good
//! search words and calling `search_manual` more than once when needed. If recall
//! turns out to be poor, this is the one file to swap for a smarter retriever.

use std::collections::HashSet;

use anyhow::Result;

/// The manual, held in memory as one string per page (index 0 = page 1 of the PDF).
pub struct Manual {
    pages: Vec<String>,
}

impl Manual {
    /// Loads the text file produced by `pdftotext`.
    pub fn load(path: &str) -> Result<Self> {
        // Read as bytes and repair any invalid UTF-8 (older pdftotext runs wrote Windows-1252
        // characters such as degree signs) instead of refusing to start.
        let text = String::from_utf8_lossy(&std::fs::read(path)?).into_owned();
        Ok(Self { pages: text.split('\x0c').map(str::to_owned).collect() })
    }

    /// Returns up to `k` best-matching pages, each formatted `"[page N]\n<text>"`
    /// so Claude can cite the page number.
    ///
    /// Scoring per page:
    ///   score = 10 * (how many DIFFERENT query words appear)
    ///         + (total occurrences of query words / sqrt(page length))
    /// The first term dominates, so a page containing *all* the search words beats a
    /// page that repeats one word many times. The second term breaks ties, and the
    /// sqrt keeps very long pages from winning just by being long.
    pub fn search(&self, query: &str, k: usize) -> Vec<String> {
        // Query words of 3+ letters only; this drops noise like "to", "of", "is".
        let terms: HashSet<String> = tokenize(query).into_iter().filter(|t| t.len() > 2 && !STOPWORDS.contains(&t.as_str())).collect();

        let mut scored: Vec<(f32, usize)> = self
            .pages
            .iter()
            .enumerate()
            .map(|(i, page)| {
                let words = tokenize(page);
                let hits = words.iter().filter(|w| terms.contains(*w)).count() as f32;
                let distinct = terms.iter().filter(|t| words.contains(t)).count() as f32;
                (distinct * 10.0 + hits / (words.len().max(1) as f32).sqrt(), i)
            })
            .filter(|(score, _)| *score > 0.0) // drop pages with no match at all
            .collect();

        // Highest score first. `total_cmp` is a safe total ordering for f32.
        scored.sort_by(|a, b| b.0.total_cmp(&a.0));

        scored
            .into_iter()
            .take(k)
            .map(|(_, i)| format!("[page {}]\n{}", i + 1, self.pages[i].trim()))
            .collect()
    }
}

/// Everyday words that appear on nearly every page and would drown out the real search
/// terms in a spoken question like "what does the nacelle valve do".
const STOPWORDS: &[&str] = &[
    "the", "and", "what", "does", "how", "who", "why", "when", "where", "which", "with", "for", "from", "this",
    "that", "are", "was", "can", "you", "your", "tell", "about", "please", "has", "have", "any", "all", "its",
    "do", "not", "use", "used", "work", "works", "mean", "means", "explain",
];

/// Lowercases and splits on anything that isn't a letter/digit.
/// "Nacelle Shutoff-Valve (AUTO)" -> ["nacelle", "shutoff", "valve", "auto"].
fn tokenize(s: &str) -> Vec<String> {
    s.split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_lowercase)
        .collect()
}
