//! The text of a word search, as it is handed to `websearch_to_tsquery`.
//!
//! Both doors to the exact arm, [`super::search_exact`] for `/api/search` and the compiler in
//! [`super::query_plan`] for `/api/query`, bind what [`word_query`] returns, so a question reads the
//! same way at each. Both have already refused a question over
//! [`MAX_INTENTION_QUERY_BYTES`](temper_core::types::query::composition::MAX_INTENTION_QUERY_BYTES),
//! which keeps it well inside the size and nesting the parser takes.

use std::borrow::Cow;

/// The most minus signs in a row that reach the parser as typed. Its operator stack holds 32, which
/// the signs share with the operators already waiting there.
const MAX_MINUS_RUN: usize = 28;

/// `query` in a form Postgres can hold and parse. An ordinary question comes back as it is.
///
/// - A NUL, which Postgres text cannot hold, becomes a space.
/// - A run of more than `MAX_MINUS_RUN` minus signs, a pasted divider for one, keeps one sign if it
///   is odd and two if it is even. Each sign negates the one after it, so that is the same negation
///   (`ends_word` names the one exception).
pub fn word_query(query: &str) -> Cow<'_, str> {
    let mut text = Cow::Borrowed(query);
    if text.contains('\0') {
        text = Cow::Owned(text.replace('\0', " "));
    }
    if pieces(&text).any(|p| p.minus_signs() > MAX_MINUS_RUN) {
        text = Cow::Owned(pieces(&text).map(Piece::shortened).collect());
    }
    text
}

/// A stretch of a query, cut where `websearch_to_tsquery` cuts it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Piece<'a> {
    /// What stands before a term: spaces, minus signs, and the characters the parser skips.
    Between(&'a str),
    /// A term: a word, which may hold minus signs of its own as `well-known` does, or a quoted
    /// phrase with its quotes. A phrase left open runs to the end of the query.
    Term(&'a str),
}

impl<'a> Piece<'a> {
    fn minus_signs(self) -> usize {
        match self {
            Piece::Between(s) => s.matches('-').count(),
            Piece::Term(_) => 0,
        }
    }

    fn shortened(self) -> Cow<'a, str> {
        let signs = self.minus_signs();
        match self {
            Piece::Between(s) if signs > MAX_MINUS_RUN => {
                let mut keep = 2 - signs % 2;
                let kept = s.chars().filter(|&c| {
                    let kept = c != '-' || keep > 0;
                    keep = keep.saturating_sub(usize::from(c == '-'));
                    kept
                });
                Cow::Owned(kept.collect())
            }
            Piece::Between(s) | Piece::Term(s) => Cow::Borrowed(s),
        }
    }
}

/// Whether `c` ends a word outside quotes, besides a quote.
///
/// Which spaces outside ASCII do varies with the Postgres version and locale. All of them count here,
/// so no run is taken for shorter than the parser finds it. A run past `MAX_MINUS_RUN` that is split
/// by a space the parser does not take for one can therefore read as the other negation.
fn ends_word(c: char) -> bool {
    c.is_whitespace() || matches!(c, '!' | '&' | '|' | '(' | ')' | '<')
}

fn pieces(query: &str) -> impl Iterator<Item = Piece<'_>> {
    let mut rest = query;
    std::iter::from_fn(move || {
        let first = rest.chars().next()?;
        let between = first == '-' || ends_word(first);
        let end = if first == '"' {
            rest[1..].find('"').map(|closing| closing + 2)
        } else if between {
            rest.find(|c: char| c != '-' && !ends_word(c))
        } else {
            rest.find(|c: char| c == '"' || ends_word(c))
        };
        let (piece, after) = rest.split_at(end.unwrap_or(rest.len()));
        rest = after;
        Some(match between {
            true => Piece::Between(piece),
            false => Piece::Term(piece),
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_ordinary_question_is_handed_on_as_it_is() {
        for query in [
            "",
            "how does the wide arm score a long resource",
            "\"quoted phrase\" plain -negated",
            "kestrel or \"red kite\" -falcon",
            "a well-known state-of-the-art --flag",
            "an \"open quote",
            "it's what we'd've said, isn't it",
            "alpha <- beta <-- gamma",
            &"-".repeat(MAX_MINUS_RUN),
        ] {
            assert!(
                matches!(word_query(query), Cow::Borrowed(q) if q == query),
                "{query:?}"
            );
        }
    }

    #[test]
    fn a_long_run_of_minus_signs_keeps_its_parity() {
        let (even, odd) = ("-".repeat(40), "-".repeat(41));
        for (query, expected) in [
            (format!("alpha {even} beta"), "alpha -- beta".to_string()),
            (format!("alpha {odd}beta"), "alpha -beta".to_string()),
            (
                format!("alpha <{even}> beta"),
                "alpha <--> beta".to_string(),
            ),
            (
                format!("{}beta", "-----<".repeat(7)),
                format!("-{}beta", "<".repeat(7)),
            ),
            (
                format!("alpha {}beta", "- ".repeat(29)),
                format!("alpha -{}beta", " ".repeat(29)),
            ),
        ] {
            assert_eq!(word_query(&query), expected);
        }
    }

    /// Minus signs inside a word or a phrase are part of it, and reach no operator stack.
    #[test]
    fn a_run_inside_a_term_is_left_alone() {
        let run = "-".repeat(40);
        for query in [
            format!("alpha{run} beta"),
            format!("\"{run}\" beta \"{run}"),
        ] {
            assert_eq!(word_query(&query), query);
        }
    }

    #[test]
    fn a_nul_becomes_a_space() {
        assert_eq!(word_query("alpha\0beta"), "alpha beta");
    }
}
