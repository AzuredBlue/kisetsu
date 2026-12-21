//! Fuzzy title scores from 0 to 100: the Indel similarity of two strings (`ratio`), and the same
//! after sorting each string's words (`token_sort_ratio`) or comparing the shared and the
//! remaining words (`token_set_ratio`).
//!
//! Lengths and edits count code points. Words are separated by whitespace.

/// The normalized Indel similarity of the two strings, from 0 to 100.
pub fn ratio(s1: &str, s2: &str) -> f64 {
    let first: Vec<char> = s1.chars().collect();
    let second: Vec<char> = s2.chars().collect();
    let total = first.len() + second.len();
    if total == 0 {
        return 100.0;
    }
    (1.0 - indel_distance(&first, &second) as f64 / total as f64) * 100.0
}

/// `ratio` of the strings with their words sorted.
pub fn token_sort_ratio(s1: &str, s2: &str) -> f64 {
    ratio(&sorted_words(s1), &sorted_words(s2))
}

/// The best `ratio` among the shared words alone and the shared words
/// followed by each string's other words. 0 when either string has no words.
pub fn token_set_ratio(s1: &str, s2: &str) -> f64 {
    let words_a = distinct_words(s1);
    let words_b = distinct_words(s2);
    if words_a.is_empty() || words_b.is_empty() {
        return 0.0;
    }
    let (shared, only_a): (Vec<&str>, Vec<&str>) =
        words_a.iter().partition(|word| words_b.contains(word));
    let mut only_b = words_b;
    only_b.retain(|word| !shared.contains(word));
    if !shared.is_empty() && (only_a.is_empty() || only_b.is_empty()) {
        return 100.0;
    }

    let shared_len = joined_len(&shared);
    let a_len = joined_len(&only_a);
    let b_len = joined_len(&only_b);
    // The space between the shared words and the others.
    let separator = usize::from(shared_len != 0);
    let shared_a_len = shared_len + separator + a_len;
    let shared_b_len = shared_len + separator + b_len;

    let others = |distance| norm_distance(distance, shared_a_len + shared_b_len);
    // The shared words against the shared words followed by one string's others differ only by
    // what follows.
    let best = if shared_len == 0 {
        0.0
    } else {
        norm_distance(separator + a_len, shared_len + shared_a_len)
            .max(norm_distance(separator + b_len, shared_len + shared_b_len))
    };
    // The others differ by their lengths at least, which often settles it.
    if others(a_len.abs_diff(b_len)) <= best {
        return best;
    }
    best.max(others(indel_distance(&joined(&only_a), &joined(&only_b))))
}

/// A distance as a score from 0 to 100, written the way token scores are computed.
fn norm_distance(distance: usize, total: usize) -> f64 {
    if total == 0 {
        return 100.0;
    }
    100.0 - 100.0 * distance as f64 / total as f64
}

fn sorted_words(text: &str) -> String {
    let mut words: Vec<&str> = text.split_whitespace().collect();
    words.sort_unstable();
    words.join(" ")
}

/// The words of the text in order, each once.
fn distinct_words(text: &str) -> Vec<&str> {
    let mut words: Vec<&str> = text.split_whitespace().collect();
    words.sort_unstable();
    words.dedup();
    words
}

/// The words joined by single spaces, as code points.
fn joined(words: &[&str]) -> Vec<char> {
    words.join(" ").chars().collect()
}

/// The length of `joined`.
fn joined_len(words: &[&str]) -> usize {
    let letters: usize = words.iter().map(|word| word.chars().count()).sum();
    letters + words.len().saturating_sub(1)
}

/// The insertions and deletions that turn one sequence into the other.
fn indel_distance(first: &[char], second: &[char]) -> usize {
    first.len() + second.len() - 2 * longest_common_subsequence(first, second)
}

fn longest_common_subsequence(first: &[char], second: &[char]) -> usize {
    if first.len() <= 64 {
        return short_common_subsequence(first, second);
    }
    // One row of the table: `row[j]` is the answer for the first characters read so far against
    // the first `j` of `second`.
    let mut row = vec![0; second.len() + 1];
    for &a in first {
        let mut diagonal = 0;
        for (j, &b) in second.iter().enumerate() {
            let above = row[j + 1];
            row[j + 1] = if a == b {
                diagonal + 1
            } else {
                above.max(row[j])
            };
            diagonal = above;
        }
    }
    row[second.len()]
}

/// `longest_common_subsequence` for a `first` of at most 64 characters, a whole row at a time.
fn short_common_subsequence(first: &[char], second: &[char]) -> usize {
    // Bit `i` of a row is clear where the answer grows by one between the first `i` and `i + 1`
    // characters of `first`.
    let mut row = u64::MAX;
    for &b in second {
        let mut equal = 0;
        for (i, &a) in first.iter().enumerate() {
            equal |= u64::from(a == b) << i;
        }
        let kept = row & equal;
        row = row.wrapping_add(kept) | (row - kept);
    }
    (0..first.len()).filter(|i| row >> i & 1 == 0).count()
}
