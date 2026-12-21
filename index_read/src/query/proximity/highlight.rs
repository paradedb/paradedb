// Copyright (c) 2023-2026 ParadeDB, Inc.
//
// This file is part of ParadeDB - Postgres for Search and Analytics
//
// This program is free software: you can redistribute it and/or modify
// it under the terms of the GNU Affero General Public License as published by
// the Free Software Foundation, either version 3 of the License, or
// (at your option) any later version.
//
// This program is distributed in the hope that it will be useful
// but WITHOUT ANY WARRANTY; without even the implied warranty of
// MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See the
// GNU Affero General Public License for more details.
//
// You should have received a copy of the GNU Affero General Public License
// along with this program. If not, see <http://www.gnu.org/licenses/>.

//! Which occurrences of a query's terms a snippet highlights.
//!
//! A snippet generator highlights every occurrence of the terms a query reports. A proximity
//! clause matches only some of them. A [`FieldFilter`] replays each proximity clause on the
//! values of a field, at the positions the index gives their tokens, and keeps the occurrences
//! of its leaves that take part in one of its matches, as `SpanTree` finds them. A `Not`
//! highlights its `include` only.

use crate::api::{FieldName, Regex};
use crate::query::SearchQueryInput;
use crate::query::pdb_query::pdb;
use crate::query::proximity::ProximityClause;
use crate::query::proximity::spans::SpanTree;
use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use tantivy::postings::POSITION_GAP;
use tantivy::schema::Field;
use tantivy::snippet::{Snippet, SnippetGenerator};
use tantivy::tokenizer::{TextAnalyzer, Token};

/// What separates the values of a field in the text a snippet is generated from.
const SEPARATOR: &str = " ";

/// The terms a `Regex` leaf expands to on the index, by pattern and `max_expansions`.
pub type Expansions = HashMap<(String, usize), HashSet<String>>;

/// Tokens of the values of a field joined by a space: their texts by byte offset. Tokens that
/// start at the same offset, such as n-grams, are told apart by their text.
type Matches = HashMap<usize, HashSet<String>>;

/// A snippet generator, with the proximity clauses that decide which occurrences it highlights.
pub struct Highlighter {
    generator: SnippetGenerator,
    /// The fields of the generator that a proximity clause searches.
    fields: Vec<FieldFilter>,
}

impl Highlighter {
    pub fn new(generator: SnippetGenerator, fields: Vec<FieldFilter>) -> Self {
        Self { generator, fields }
    }

    pub fn generator_mut(&mut self) -> &mut SnippetGenerator {
        &mut self.generator
    }

    /// The best snippet of `values`, joined by a space.
    pub fn snippet(&self, values: &[String]) -> Snippet {
        let text = join(values);
        if self.fields.is_empty() {
            return self.generator.snippet(&text);
        }
        let matches = self.matches(values);
        self.generator
            .snippet_filtered(&text, |field, token| keeps(&matches, field, token))
    }

    /// The snippets of `values`, joined by a space.
    pub fn snippets(&self, values: &[String]) -> Vec<Snippet> {
        let text = join(values);
        if self.fields.is_empty() {
            return self.generator.snippets(&text);
        }
        let matches = self.matches(values);
        self.generator
            .snippets_filtered(&text, |field, token| keeps(&matches, field, token))
    }

    /// The tokens to highlight, by field a proximity clause searches.
    fn matches(&self, values: &[String]) -> HashMap<Field, Matches> {
        self.fields
            .iter()
            .map(|field| (field.field, field.matches(values)))
            .collect()
    }
}

/// `values` joined by a space.
fn join(values: &[String]) -> Cow<'_, str> {
    match values {
        [value] => Cow::Borrowed(value.as_str()),
        _ => Cow::Owned(values.join(SEPARATOR)),
    }
}

/// Whether to highlight `token`, which matched in `field`: always, in a field no proximity
/// clause searches.
fn keeps(matches: &HashMap<Field, Matches>, field: Field, token: &Token) -> bool {
    matches.get(&field).is_none_or(|matches| {
        matches
            .get(&token.offset_from)
            .is_some_and(|texts| texts.contains(&token.text))
    })
}

/// What a snippet replays on the values of one field.
pub struct FieldFilter {
    field: Field,
    analyzer: RefCell<TextAnalyzer>,
    /// The proximity clauses the query searches in this field.
    clauses: Vec<ProximityClause>,
    expansions: Expansions,
    /// The terms the rest of the query searches in this field, lowercased: each of their
    /// occurrences is highlighted.
    open_terms: HashSet<String>,
    /// The terms of the leaves of `clauses`, expanded: the only tokens a replay reads.
    leaf_terms: HashSet<String>,
}

impl FieldFilter {
    pub fn new(
        field: Field,
        analyzer: TextAnalyzer,
        clauses: Vec<ProximityClause>,
        expansions: Expansions,
        open_terms: HashSet<String>,
    ) -> Self {
        let leaf_terms = clauses
            .iter()
            .flat_map(leaves)
            .flat_map(|leaf| match leaf {
                ProximityClause::Term(term) => vec![term.clone()],
                _ => Vec::new(),
            })
            .chain(expansions.values().flatten().cloned())
            .collect();
        Self {
            field,
            analyzer: RefCell::new(analyzer),
            clauses,
            expansions,
            open_terms,
            leaf_terms,
        }
    }

    /// The tokens to highlight in `values` joined by a space.
    fn matches(&self, values: &[String]) -> Matches {
        let tokens = self.tokens(values);
        let mut matched = Vec::new();
        for clause in &self.clauses {
            self.evaluate(clause, &tokens).matched_leaves(&mut matched);
        }
        // at its position, a leaf keeps only the tokens it matches
        let leaf_tokens = matched.into_iter().flat_map(|(leaf, position)| {
            tokens
                .leaves
                .get(&position)
                .into_iter()
                .flatten()
                .filter(move |(_, text)| self.leaf_matches(leaf, text))
        });
        let mut matches = Matches::new();
        for (offset, text) in tokens.open.iter().chain(leaf_tokens) {
            matches.entry(*offset).or_default().insert(text.clone());
        }
        matches
    }

    /// Whether the `Term` or `Regex` leaf `leaf` matches a token whose text is `text`.
    fn leaf_matches(&self, leaf: &ProximityClause, text: &str) -> bool {
        match leaf {
            ProximityClause::Term(term) => term == text,
            ProximityClause::Regex {
                pattern,
                max_expansions,
            } => self
                .expansions(pattern, *max_expansions)
                .is_some_and(|terms| terms.contains(text)),
            _ => unreachable!("a leaf is a `Term` or a `Regex`"),
        }
    }

    /// The terms a `Regex` leaf expands to on the index.
    fn expansions(&self, pattern: &Regex, max_expansions: usize) -> Option<&HashSet<String>> {
        self.expansions
            .get(&(pattern.as_str().to_string(), max_expansions))
    }

    /// `clause` evaluated on `tokens`.
    fn evaluate<'a>(&self, clause: &'a ProximityClause, tokens: &Tokens) -> SpanTree<'a> {
        SpanTree::evaluate(clause, &mut |leaf| self.leaf_positions(leaf, tokens))
    }

    /// The sorted, deduplicated positions of the tokens a `Term` or `Regex` leaf matches.
    fn leaf_positions(&self, leaf: &ProximityClause, tokens: &Tokens) -> Vec<u32> {
        let mut positions: Vec<u32> = match leaf {
            ProximityClause::Term(term) => tokens
                .positions
                .get(term.as_str())
                .cloned()
                .unwrap_or_default(),
            ProximityClause::Regex {
                pattern,
                max_expansions,
            } => self
                .expansions(pattern, *max_expansions)
                .into_iter()
                .flatten()
                .filter_map(|term| tokens.positions.get(term.as_str()))
                .flatten()
                .copied()
                .collect(),
            _ => unreachable!("a leaf is a `Term` or a `Regex`"),
        };
        positions.sort_unstable();
        positions.dedup();
        positions
    }

    /// The tokens of `values`, at the position the index gives them: each value is tokenized
    /// on its own, and starts [`POSITION_GAP`] after the end of the previous one, as in
    /// tantivy's `PostingsWriter::index_text`.
    fn tokens(&self, values: &[String]) -> Tokens {
        let mut analyzer = self.analyzer.borrow_mut();
        let mut tokens = Tokens::default();
        let mut start = 0u32;
        let mut value_offset = 0usize;
        for value in values {
            let mut end = start;
            let mut stream = analyzer.token_stream(value);
            while let Some(token) = stream.next() {
                let position = start + token.position as u32;
                end = end.max(position + token.position_length as u32);
                let offset = value_offset + token.offset_from;
                if self.leaf_terms.contains(&token.text) {
                    tokens
                        .positions
                        .entry(token.text.clone())
                        .or_default()
                        .push(position);
                    tokens
                        .leaves
                        .entry(position)
                        .or_default()
                        .push((offset, token.text.clone()));
                }
                // as the snippet generator looks terms up
                if !self.open_terms.is_empty()
                    && self.open_terms.contains(&token.text.to_lowercase())
                {
                    tokens.open.push((offset, token.text.clone()));
                }
            }
            start = end + POSITION_GAP;
            value_offset += value.len() + SEPARATOR.len();
        }
        tokens
    }
}

/// The tokens of the values of a field that a replay reads.
#[derive(Default)]
struct Tokens {
    /// The positions of the tokens of a leaf, by text, as the index stores it.
    positions: HashMap<String, Vec<u32>>,
    /// The tokens of a leaf, by position: their byte offset in the values joined by a space, and
    /// their text.
    leaves: HashMap<u32, Vec<(usize, String)>>,
    /// The tokens of the rest of the query, as `leaves`.
    open: Vec<(usize, String)>,
}

/// Every `Term` and `Regex` leaf of `clause`, `exclude` included: a replay reads them all.
pub fn leaves(clause: &ProximityClause) -> Vec<&ProximityClause> {
    match clause {
        ProximityClause::Uninitialized => Vec::new(),
        ProximityClause::Term(_) | ProximityClause::Regex { .. } => vec![clause],
        ProximityClause::Clauses(clauses) => clauses.iter().flat_map(leaves).collect(),
        ProximityClause::Proximity { left, right, .. } => {
            leaves(left).into_iter().chain(leaves(right)).collect()
        }
        ProximityClause::Not {
            include, exclude, ..
        } => leaves(include).into_iter().chain(leaves(exclude)).collect(),
    }
}

/// `query` without the operands of its `must_not`s, at any depth, replaced by `Empty`: a
/// snippet highlights nothing a row must not match.
pub fn without_exclusions(query: &SearchQueryInput) -> SearchQueryInput {
    let mut query = query.clone();
    query.visit(&mut |query| {
        if let SearchQueryInput::Boolean { must_not, .. } = query {
            must_not.fill(SearchQueryInput::Empty);
        }
    });
    query
}

/// Splits `query` into its proximity clauses, with their fields, and the rest of the query, in
/// which each of them is replaced by `Empty`. Only the terms of the rest are read, so its shape
/// does not need to keep its meaning.
pub fn split_proximity(
    query: &SearchQueryInput,
) -> (SearchQueryInput, Vec<(FieldName, ProximityClause)>) {
    let mut clauses = Vec::new();
    let mut rest = query.clone();
    rest.visit(&mut |query| {
        if let SearchQueryInput::FieldedQuery {
            field,
            query: inner,
        } = query
            && let Some(clause) = proximity_clause(inner)
        {
            clauses.push((field.clone(), clause));
            *query = SearchQueryInput::Empty;
        }
    });
    (rest, clauses)
}

/// The proximity clause a fielded query searches, under any score adjustment.
fn proximity_clause(query: &pdb::Query) -> Option<ProximityClause> {
    match query {
        pdb::Query::Proximity { clause } => Some(clause.clone()),
        pdb::Query::ScoreAdjusted { query, .. } => proximity_clause(query),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::query::proximity::ProximityDistance::{self, AnyOrder, InOrder};
    use crate::query::proximity::spans::tests::{WORDS, arbitrary_clause};
    use proptest::prelude::*;
    use tantivy::tokenizer::{NgramTokenizer, SimpleTokenizer};

    fn term(text: &str) -> ProximityClause {
        ProximityClause::Term(text.to_string())
    }

    fn regex(pattern: &str, max_expansions: usize) -> ProximityClause {
        ProximityClause::Regex {
            pattern: Regex::new(pattern).unwrap(),
            max_expansions,
        }
    }

    fn near(
        left: ProximityClause,
        distance: ProximityDistance,
        right: ProximityClause,
    ) -> ProximityClause {
        ProximityClause::Proximity {
            left: Box::new(left),
            distance,
            right: Box::new(right),
        }
    }

    fn not(
        include: ProximityClause,
        exclude: ProximityClause,
        pre: Option<u32>,
        post: Option<u32>,
    ) -> ProximityClause {
        ProximityClause::Not {
            include: Box::new(include),
            exclude: Box::new(exclude),
            pre_distance: pre,
            post_distance: post,
        }
    }

    /// `values` joined by a space, with the words `field` highlights in brackets.
    fn highlighted(field: &FieldFilter, values: &[&str]) -> String {
        let values: Vec<String> = values.iter().map(|v| v.to_string()).collect();
        let matches = field.matches(&values);
        let text = values.join(SEPARATOR);
        let mut offset = 0;
        let words: Vec<String> = text
            .split(' ')
            .map(|word| {
                let marked = if matches
                    .get(&offset)
                    .is_some_and(|texts| texts.contains(word))
                {
                    format!("[{word}]")
                } else {
                    word.to_string()
                };
                offset += word.len() + 1;
                marked
            })
            .collect();
        words.join(" ")
    }

    /// A clause, its regex expansions, the terms of the rest of the query, the values, and the
    /// values with the words highlighted in brackets.
    type Case = (
        ProximityClause,
        Expansions,
        &'static [&'static str],
        &'static [&'static str],
        &'static str,
    );

    #[test]
    fn highlights_the_occurrences_a_clause_keeps() {
        // `sho.*` capped to one expansion on the index: `shoes`
        let shoes = || {
            Expansions::from([(
                ("sho.*".to_string(), 1),
                HashSet::from(["shoes".to_string()]),
            )])
        };
        let cases: Vec<Case> = vec![
            // an excluded occurrence
            (
                not(
                    term("timeout"),
                    near(term("no"), InOrder(0), term("more")),
                    Some(0),
                    None,
                ),
                Expansions::new(),
                &[],
                &["no more timeout then timeout on node"],
                "no more timeout then [timeout] on node",
            ),
            // a term that pairs with nothing; the token between is inside the span, not a leaf
            (
                near(term("red"), AnyOrder(1), term("shoes")),
                Expansions::new(),
                &[],
                &["red x shoes and then red"],
                "[red] x [shoes] and then red",
            ),
            // a term of the rest of the query, everywhere and in any case
            (
                near(term("red"), AnyOrder(1), term("shoes")),
                Expansions::new(),
                &["red"],
                &["red x shoes and then Red"],
                "[red] x [shoes] and then [Red]",
            ),
            // `no` excludes the second `timeout`, inside the span the first one makes with `node`
            (
                near(
                    not(term("timeout"), term("no"), Some(0), None),
                    AnyOrder(3),
                    term("node"),
                ),
                Expansions::new(),
                &[],
                &["timeout no timeout node"],
                "[timeout] no timeout [node]",
            ),
            // the second `a` pairs with no `b`
            (
                near(
                    near(term("a"), AnyOrder(0), term("b")),
                    AnyOrder(10),
                    term("c"),
                ),
                Expansions::new(),
                &[],
                &["a b z a z c"],
                "[a] [b] z a z [c]",
            ),
            // the first `c` is inside the match `[0, 5)`, but follows nothing
            (
                near(
                    near(term("a"), InOrder(3), term("b")),
                    InOrder(0),
                    term("c"),
                ),
                Expansions::new(),
                &[],
                &["a c x b c"],
                "[a] c x [b] [c]",
            ),
            // `b c` is inside the match `[0, 5)`, but `e` does not follow it
            (
                near(
                    ProximityClause::Clauses(vec![
                        near(term("a"), InOrder(2), term("d")),
                        near(term("b"), InOrder(0), term("c")),
                    ]),
                    InOrder(0),
                    term("e"),
                ),
                Expansions::new(),
                &[],
                &["a b c d e"],
                "[a] b c [d] [e]",
            ),
            // values are apart as on the index: red 0, shoes 2, red 4, shoes 5
            (
                near(term("red"), AnyOrder(0), term("shoes")),
                Expansions::new(),
                &[],
                &["red", "shoes", "red shoes"],
                "red shoes [red] [shoes]",
            ),
            // one token between the first two values on the index
            (
                near(term("red"), InOrder(1), term("shoes")),
                Expansions::new(),
                &[],
                &["red", "shoes", "red shoes"],
                "[red] [shoes] [red] [shoes]",
            ),
            // a term of the rest of the query is found in any value
            (
                near(term("x"), AnyOrder(0), term("y")),
                Expansions::new(),
                &["red"],
                &["", "a", "red"],
                " a [red]",
            ),
            // a regex matches its index expansions only
            (
                near(regex("sho.*", 1), AnyOrder(2), term("red")),
                shoes(),
                &[],
                &["shoe shoes red"],
                "shoe [shoes] [red]",
            ),
            // the same pattern with another cap expands to other terms
            (
                near(regex("sho.*", 2), AnyOrder(2), term("red")),
                shoes(),
                &[],
                &["shoe shoes red"],
                "shoe shoes red",
            ),
        ];
        for (clause, expansions, open_terms, values, expected) in cases {
            let field = FieldFilter::new(
                Field::from_field_id(0),
                TextAnalyzer::from(SimpleTokenizer::default()),
                vec![clause.clone()],
                expansions,
                open_terms.iter().map(|t| t.to_string()).collect(),
            );
            assert_eq!(highlighted(&field, values), expected, "{clause:?}");
        }
    }

    #[test]
    fn tokens_at_one_position_or_offset_are_told_apart() {
        let field = Field::from_field_id(0);
        let filter = |analyzer: TextAnalyzer, clauses| {
            FieldFilter::new(field, analyzer, clauses, Expansions::new(), HashSet::new())
        };
        let text = |texts: &[&str]| -> HashSet<String> {
            texts.iter().map(|text| text.to_string()).collect()
        };

        // an n-gram tokenizer gives every gram of a value the same position
        let trigrams = || TextAnalyzer::from(NgramTokenizer::new(3, 3, false).unwrap());
        let grams = filter(
            trigrams(),
            vec![near(term("sho"), AnyOrder(0), term("hoe"))],
        );
        assert_eq!(
            grams.matches(&["shoes".to_string()]),
            Matches::from([(0, text(&["sho"])), (1, text(&["hoe"]))])
        );

        // `ru` and `rus` both start at byte 0, at position 0: `ru` matches, `rus` pairs with no
        // `bar`, so a filter on the position or the offset alone would keep `rus` too
        let prefixes = || TextAnalyzer::from(NgramTokenizer::prefix_only(2, 3).unwrap());
        let clauses = vec![term("ru"), near(term("rus"), InOrder(0), term("bar"))];
        assert_eq!(
            filter(prefixes(), clauses.clone()).matches(&["rust".to_string()]),
            Matches::from([(0, text(&["ru"]))])
        );
        let generator = SnippetGenerator::new(
            [("ru".to_string(), 1.0), ("rus".to_string(), 1.0)].into(),
            prefixes(),
            field,
            150,
        );
        let highlighter = Highlighter::new(generator, vec![filter(prefixes(), clauses)]);
        assert_eq!(
            highlighter.snippet(&["rust".to_string()]).to_html(),
            "<b>ru</b>s"
        );
    }

    /// The `Term` and `Regex` leaves of `clause` that can take part in a match: every leaf but
    /// those of an `exclude`.
    fn positive_leaves(clause: &ProximityClause) -> Vec<&ProximityClause> {
        match clause {
            ProximityClause::Not { include, .. } => positive_leaves(include),
            ProximityClause::Clauses(clauses) => clauses.iter().flat_map(positive_leaves).collect(),
            ProximityClause::Proximity { left, right, .. } => positive_leaves(left)
                .into_iter()
                .chain(positive_leaves(right))
                .collect(),
            _ => leaves(clause),
        }
    }

    /// Checks, on a row of `values` indexed in RAM, that each clause replayed finds the spans
    /// the index finds, and that the clauses together highlight some occurrences if and only if
    /// one of them matches, each an occurrence of a leaf of a matching clause.
    fn check_replay(
        clauses: &[ProximityClause],
        values: &[String],
        analyzer: Option<TextAnalyzer>,
    ) {
        use crate::query::proximity::spans::SpanSource;
        use crate::query::proximity::spans::tests::ram_index;
        use tantivy::DocSet;

        let (index, field) = ram_index(&[values.to_vec()], analyzer);
        let searcher = index.reader().unwrap().searcher();
        let segment = searcher.segment_reader(0);

        let mut expansions = Expansions::new();
        for leaf in clauses.iter().flat_map(leaves) {
            if let ProximityClause::Regex {
                pattern,
                max_expansions,
            } = leaf
            {
                expansions
                    .entry((pattern.as_str().to_string(), *max_expansions))
                    .or_default()
                    .extend(
                        leaf.terms(field, Some(segment))
                            .unwrap()
                            .map(|t| t.into_owned()),
                    );
            }
        }
        let analyzer = index.tokenizer_for_field(field).unwrap();
        let replay = FieldFilter::new(
            field,
            analyzer,
            clauses.to_vec(),
            expansions,
            HashSet::new(),
        );
        let tokens = replay.tokens(values);
        let mut matching = Vec::new();
        for clause in clauses {
            let mut source = SpanSource::build(field, segment, clause, false).unwrap();
            let indexed = if source.seek(0) == 0 {
                source.spans().to_vec()
            } else {
                Vec::new()
            };
            let replayed = replay.evaluate(clause, &tokens);
            assert_eq!(replayed.spans(), &indexed[..], "{clause:?} on {values:?}");
            if !indexed.is_empty() {
                matching.extend(positive_leaves(clause));
            }
        }

        let matches = replay.matches(values);
        assert_eq!(
            matches.is_empty(),
            matching.is_empty(),
            "{clauses:?} on {values:?}"
        );
        let text = values.join(SEPARATOR);
        for (offset, texts) in &matches {
            for token in texts {
                assert_eq!(&text[*offset..*offset + token.len()], token);
                assert!(
                    matching.iter().any(|leaf| replay.leaf_matches(leaf, token)),
                    "{token} in {clauses:?} on {values:?}"
                );
            }
        }
    }

    /// A row of 1 to 3 values of 1 to 8 words of `WORDS`.
    fn arbitrary_values() -> impl Strategy<Value = Vec<String>> {
        prop::collection::vec(
            prop::collection::vec(prop::sample::select(&WORDS[..]), 1..8)
                .prop_map(|words| words.join(" ")),
            1..4,
        )
    }

    /// A tokenizer that gives several grams one position: every gram of a value of 1 or 2
    /// letters, or only its prefixes.
    fn ngrams(prefix_only: bool) -> TextAnalyzer {
        TextAnalyzer::from(NgramTokenizer::new(1, 2, prefix_only).unwrap())
    }

    /// A row of 1 to 3 values of 1 to 3 words of 1 to 3 letters of `WORDS`.
    fn arbitrary_grams() -> impl Strategy<Value = Vec<String>> {
        let word = prop::collection::vec(prop::sample::select(&WORDS[..]), 1..4)
            .prop_map(|letters| letters.concat());
        prop::collection::vec(
            prop::collection::vec(word, 1..4).prop_map(|words| words.join(" ")),
            1..4,
        )
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(128))]
        #[test]
        fn a_replayed_clause_matches_as_on_the_index(
            clauses in prop::collection::vec(arbitrary_clause(), 1..3),
            values in arbitrary_values(),
        ) {
            check_replay(&clauses, &values, None);
        }

        #[test]
        fn a_replayed_clause_matches_as_on_an_ngram_index(
            clauses in prop::collection::vec(arbitrary_clause(), 1..3),
            values in arbitrary_grams(),
            prefix_only in any::<bool>(),
        ) {
            check_replay(&clauses, &values, Some(ngrams(prefix_only)));
        }
    }
}
