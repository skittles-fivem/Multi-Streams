//! Searching the downloads list by name and link.

use crate::display_path::canonical_decomposition;
use crate::text::is_space;

/// A search as typed: words that must all appear, whatever their case and however their accents
/// are encoded. No words match everything.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SearchQuery {
    words: Vec<String>,
}

/// Text in the form it's compared in. With letters and accents taken apart, typing "cafe" also finds
/// "café"; the original, which put them together, found it only once the accent was typed.
fn normalized(text: &str) -> String {
    canonical_decomposition(text).to_lowercase()
}

impl SearchQuery {
    pub fn new(typed: &str) -> Self {
        let words = normalized(typed)
            .split(is_space)
            .filter(|word| !word.is_empty())
            .map(str::to_owned)
            .collect();
        Self { words }
    }

    pub fn words(&self) -> &[String] {
        &self.words
    }

    /// Whether it asks for nothing, and so matches everything.
    pub fn is_empty(&self) -> bool {
        self.words.is_empty()
    }

    /// Whether each word is somewhere in a download's name or link.
    pub fn matches(&self, file_name: &str, url: &str) -> bool {
        if self.is_empty() {
            return true;
        }
        let (name, url) = (normalized(file_name), normalized(url));
        // No word holds a space, so none could match across the two.
        self.words
            .iter()
            .all(|word| name.contains(word.as_str()) || url.contains(word.as_str()))
    }

    /// The items that match, in their order. `text` gives an item's name and link.
    pub fn filter<'a, T>(&self, items: &'a [T], text: impl Fn(&T) -> (&str, &str)) -> Vec<&'a T> {
        items
            .iter()
            .filter(|item| {
                let (file_name, url) = text(item);
                self.matches(file_name, url)
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use multi_streams_testkit::Random;

    type Sample = (&'static str, &'static str);

    const UBUNTU: Sample = (
        "Ubuntu-24.04-desktop-amd64.iso",
        "https://releases.ubuntu.com/24.04/ubuntu-24.04-desktop-amd64.iso",
    );
    const NODE: Sample = (
        "Node-v22.1.0-linux-x64.tar.gz",
        "https://nodejs.org/dist/v22.1.0/node-v22.1.0-linux-x64.tar.gz",
    );
    const DEBIAN: Sample = (
        "Debian-12.5.0-netinst.iso",
        "https://cdimage.debian.org/debian-cd/current/amd64/iso-cd/debian-12.5.0-amd64-netinst.iso",
    );
    const BUNNY: Sample = (
        "Big_Buck_Bunny_1080p.mp4",
        "https://commondatastorage.googleapis.com/gtv-videos-bucket/sample/BigBuckBunny.mp4",
    );
    const CAFE: Sample = (
        "caf\u{e9}_recording.mp3",
        "https://example.com/audio/caf%C3%A9.mp3",
    );
    const SAMPLES: [Sample; 5] = [UBUNTU, NODE, DEBIAN, BUNNY, CAFE];

    fn matches((name, url): Sample, typed: &str) -> bool {
        SearchQuery::new(typed).matches(name, url)
    }

    fn filter(typed: &str) -> Vec<Sample> {
        SearchQuery::new(typed)
            .filter(&SAMPLES, |(name, url)| (name, url))
            .into_iter()
            .copied()
            .collect()
    }

    // --- e2e/downloadSearch.spec.ts ---

    #[test]
    fn empty_or_whitespace_query_matches_everything() {
        assert!(matches(UBUNTU, ""));
        assert!(matches(UBUNTU, "   "));
        assert_eq!(filter(""), SAMPLES);
        assert_eq!(filter("   \t  "), SAMPLES);
    }

    #[test]
    fn case_insensitive_substring_match_on_file_name() {
        // With no link, so that only the name can match.
        let name_has = |(name, _): Sample, typed| matches((name, ""), typed);
        assert!(name_has(UBUNTU, "ubuntu"));
        assert!(name_has(UBUNTU, "UBUNTU"));
        assert!(name_has(UBUNTU, "amd64"));
        assert!(name_has(NODE, "node"));
        assert!(name_has(NODE, "TAR.GZ"));
        assert!(name_has(DEBIAN, "debian"));
    }

    #[test]
    fn matches_against_url_if_file_name_does_not_match() {
        assert!(matches(UBUNTU, "releases"));
        assert!(matches(DEBIAN, "cdimage"));
        assert!(matches(BUNNY, "commondatastorage"));
    }

    #[test]
    fn multi_token_and_search_matches_across_name_and_url() {
        assert!(matches(UBUNTU, "ubuntu iso"));
        assert!(matches(UBUNTU, "ubuntu 24.04 desktop"));
        assert!(!matches(UBUNTU, "ubuntu 24.04 windows"));
        assert!(matches(BUNNY, "bunny 1080p"));
        // One word only in the name, the other only in the link.
        assert!(matches(BUNNY, "1080p googleapis"));
    }

    #[test]
    fn unicode_normalization_matches_composed_and_decomposed_characters() {
        let (composed, decomposed) = ("caf\u{e9}", "cafe\u{301}");
        assert!(matches(CAFE, composed));
        assert!(matches(CAFE, decomposed));
        assert_eq!(SearchQuery::new(decomposed), SearchQuery::new(composed));
        // A name saved decomposed is found too.
        assert!(matches(("CAFE\u{301}.mp3", ""), composed));
        // Unlike in the original, the plain letters are enough.
        assert!(matches(CAFE, "cafe"));
        assert!(!matches(UBUNTU, "\u{fc}buntu"));
    }

    #[test]
    fn filters_array_preserving_original_order() {
        assert_eq!(filter("iso"), [UBUNTU, DEBIAN]);
        assert!(filter("nonexistent_file").is_empty());
    }

    #[test]
    fn search_tokens_and_token_array_matching_avoid_redundant_string_splitting() {
        let query = SearchQuery::new("  UBUNTU   Desktop  ");
        assert_eq!(query.words(), ["ubuntu", "desktop"]);
        assert!(SearchQuery::new("   ").is_empty());
        assert!(query.matches(UBUNTU.0, UBUNTU.1));
        assert!(!query.matches(NODE.0, NODE.1));
    }

    // --- new ---

    #[test]
    fn any_piece_of_a_name_finds_it() {
        const LETTERS: [char; 9] = ['a', 'B', '\u{e9}', '\u{301}', 'ß', 'Σ', '한', '.', '🎬'];
        for seed in 0..2000 {
            let mut random = Random(seed);
            let length = 1 + random.below(12);
            let name: String = (0..length)
                .map(|_| LETTERS[random.below(9) as usize])
                .collect();
            // Cut from the form it's compared in, where an accent is a letter of its own.
            let form = normalized(&name);
            let letters: Vec<char> = form.chars().collect();
            let from = random.below(letters.len() as u64) as usize;
            let piece: String = letters[from..].iter().collect();
            if normalized(&piece) != piece {
                continue;
            }
            assert!(SearchQuery::new(&piece).matches(&name, ""), "seed {seed}");
            assert!(SearchQuery::new(&name).matches(&form, ""), "seed {seed}");
            let missing = SearchQuery::new(&format!("{piece} zzz"));
            assert!(!missing.matches(&name, ""), "seed {seed}");
        }
    }
}
