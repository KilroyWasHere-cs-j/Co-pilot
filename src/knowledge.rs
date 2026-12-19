//! Searches the C-130J manual.
//!
//! The PDF is converted to plain text once (`pdftotext -layout`). `pdftotext`
//! separates pages with a form-feed character (`\x0c`), so splitting on it gives
//! us one string per page and a free page number for citations.
//!
//! Search is a keyword ranker (BM25), no AI or embeddings: fast and dependency-free. If recall turns out
//! to be poor, this is the one file to swap for a smarter retriever.

use std::collections::HashMap;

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
    /// Ranking is BM25: a rare word ("intc") counts for much more than a common one ("next"),
    /// repeats count less and less, and long pages don't win just by being long. Words are
    /// stemmed, pilot phrasing is expanded to the manual's wording (see [`SYNONYMS`]), and
    /// contents pages are left out.
    pub fn search(&self, query: &str, k: usize) -> Vec<String> {
        const K1: f32 = 1.2;
        const B: f32 = 0.75;

        // Each term with its weight: the pilot's own words 1.0, added synonyms a bit less.
        let said: Vec<String> = tokenize(query).into_iter().filter(|t| t.len() > 2 && !STOPWORDS.contains(&t.as_str())).collect();
        let mut terms: HashMap<String, f32> = HashMap::new();
        for word in &said {
            for (from, to) in SYNONYMS {
                if stem(word) == stem(from) {
                    for t in *to {
                        terms.entry(stem(t)).or_insert(0.8);
                    }
                }
            }
        }
        terms.extend(said.iter().map(|w| (stem(w), 1.0)));

        let pages: Vec<(usize, Vec<String>)> = self
            .pages
            .iter()
            .enumerate()
            .filter(|(_, p)| !p.contains("..........")) // contents and index pages
            .map(|(i, p)| (i, tokenize(p).iter().map(|w| stem(w)).collect()))
            .collect();
        let average = pages.iter().map(|(_, w)| w.len()).sum::<usize>() as f32 / pages.len().max(1) as f32;
        // Inverse document frequency: how unusual each term is across the manual.
        let rarity: HashMap<&String, f32> = terms
            .keys()
            .map(|t| {
                let with = pages.iter().filter(|(_, w)| w.contains(t)).count() as f32;
                (t, (1.0 + (pages.len() as f32 - with + 0.5) / (with + 0.5)).ln())
            })
            .collect();

        let mut scored: Vec<(f32, usize)> = pages
            .iter()
            .map(|(i, words)| {
                let length = K1 * (1.0 - B + B * words.len() as f32 / average);
                let score = terms
                    .iter()
                    .map(|(t, weight)| {
                        let n = words.iter().filter(|w| *w == t).count() as f32;
                        weight * rarity[t] * n * (K1 + 1.0) / (n + length)
                    })
                    .sum::<f32>();
                (score, *i)
            })
            .filter(|(score, _)| *score > 0.0) // drop pages with no match at all
            .collect();

        // Highest score first; ties in page order. `total_cmp` is a safe total ordering for f32.
        scored.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)));

        scored
            .into_iter()
            .take(k)
            .map(|(_, i)| format!("[page {}]\n{}", i + 1, self.pages[i].trim()))
            .collect()
    }
}

/// How a pilot says it -> the words the manual uses.
const SYNONYMS: &[(&str, &[&str])] = &[
    ("step", &["sequence", "intc"]),
    ("skip", &["sequence", "intc"]),
    ("advance", &["sequence", "intc"]),
    ("direct", &["intc"]),
    ("move", &["legs"]),
];

/// Everyday words that appear on nearly every page and would drown out the real search
/// terms in a spoken question like "what does the nacelle valve do".
const STOPWORDS: &[&str] = &[
    "the", "and", "what", "does", "how", "who", "why", "when", "where", "which", "with", "for", "from", "this",
    "that", "are", "was", "can", "you", "your", "tell", "about", "please", "has", "have", "any", "all", "its",
    "do", "not", "use", "used", "work", "works", "mean", "means", "explain",
];

/// Cuts common endings so "sequenced", "sequencing" and "sequence" match.
fn stem(word: &str) -> String {
    let mut w = word;
    for ending in ["ing", "ed", "es", "s", "e"] {
        if let Some(short) = w.strip_suffix(ending).filter(|s| s.len() >= 3) {
            w = short;
            break;
        }
    }
    w.strip_suffix('e').filter(|s| s.len() >= 3).unwrap_or(w).to_string()
}

/// Lowercases and splits on anything that isn't a letter/digit.
/// "Nacelle Shutoff-Valve (AUTO)" -> ["nacelle", "shutoff", "valve", "auto"].
fn tokenize(s: &str) -> Vec<String> {
    s.split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_lowercase)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endings_are_ignored() {
        for w in ["sequence", "sequenced", "sequences", "sequencing"] {
            assert_eq!(stem(w), "sequenc", "{w}");
        }
    }

    /// The question that failed in a live session: the answer is on the sequencing and DIR INTC pages.
    #[test]
    fn stepping_to_a_waypoint_finds_the_right_pages() {
        let m = Manual::load("data/c130j_manual.txt").unwrap();
        let found = m.search("How do I step to the next waypoint?", 4).join("\n");
        assert!(found.contains("MAN: the next waypoint") && found.contains("When the DIR INTC key is pressed"), "{}",
            m.search("How do I step to the next waypoint?", 8).iter().map(|p| p.lines().next().unwrap()).collect::<Vec<_>>().join(" "));
    }
}
