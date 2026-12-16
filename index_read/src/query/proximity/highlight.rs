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
//! of its leaves that take part in one of its matches: see [`SpanTree`]. A `Not` highlights its
//! `include` only.

use crate::api::FieldName;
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
        let mut matched = HashSet::new();
        for clause in &self.clauses {
            self.evaluate(clause, &tokens)
                .matched_positions(&mut matched);
        }
        let mut matches = Matches::new();
        let leaf_tokens = matched
            .iter()
            .filter_map(|position| tokens.leaves.get(position))
            .flatten();
        for (offset, text) in tokens.open.iter().chain(leaf_tokens) {
            matches.entry(*offset).or_default().insert(text.clone());
        }
        matches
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
                .expansions
                .get(&(pattern.as_str().to_string(), *max_expansions))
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
    use crate::api::Regex;
    use crate::query::proximity::ProximityDistance;
    use tantivy::tokenizer::{NgramTokenizer, SimpleTokenizer};

    fn term(text: &str) -> ProximityClause {
        ProximityClause::Term(text.to_string())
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

    fn filter(clauses: Vec<ProximityClause>, open_terms: &[&str]) -> FieldFilter {
        filter_with(clauses, Expansions::new(), open_terms)
    }

    fn filter_with(
        clauses: Vec<ProximityClause>,
        expansions: Expansions,
        open_terms: &[&str],
    ) -> FieldFilter {
        FieldFilter::new(
            Field::from_field_id(0),
            TextAnalyzer::from(SimpleTokenizer::default()),
            clauses,
            expansions,
            open_terms.iter().map(|t| t.to_string()).collect(),
        )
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

    #[test]
    fn an_excluded_occurrence_is_not_highlighted() {
        let clause = not(
            term("timeout"),
            near(term("no"), ProximityDistance::InOrder(0), term("more")),
            Some(0),
            None,
        );
        assert_eq!(
            highlighted(
                &filter(vec![clause], &[]),
                &["no more timeout then timeout on node"]
            ),
            "no more timeout then [timeout] on node"
        );
    }

    #[test]
    fn a_term_that_pairs_with_nothing_is_not_highlighted() {
        // the token between the two is inside the span, but is not a leaf
        let clause = near(term("red"), ProximityDistance::AnyOrder(1), term("shoes"));
        assert_eq!(
            highlighted(&filter(vec![clause], &[]), &["red x shoes and then red"]),
            "[red] x [shoes] and then red"
        );
    }

    #[test]
    fn a_term_of_the_rest_of_the_query_is_highlighted_everywhere() {
        let clause = near(term("red"), ProximityDistance::AnyOrder(1), term("shoes"));
        assert_eq!(
            highlighted(
                &filter(vec![clause], &["red"]),
                &["red x shoes and then Red"]
            ),
            "[red] x [shoes] and then [Red]"
        );
    }

    #[test]
    fn a_nested_exclusion_holds_inside_the_outer_span() {
        // `no` excludes the second `timeout`, inside the span the first one makes with `node`
        let clause = near(
            not(term("timeout"), term("no"), Some(0), None),
            ProximityDistance::AnyOrder(3),
            term("node"),
        );
        assert_eq!(
            highlighted(&filter(vec![clause], &[]), &["timeout no timeout node"]),
            "[timeout] no timeout [node]"
        );
    }

    #[test]
    fn a_nested_pair_holds_inside_the_outer_span() {
        // the second `a` pairs with no `b`
        let clause = near(
            near(term("a"), ProximityDistance::AnyOrder(0), term("b")),
            ProximityDistance::AnyOrder(10),
            term("c"),
        );
        assert_eq!(
            highlighted(&filter(vec![clause], &[]), &["a b z a z c"]),
            "[a] [b] z a z [c]"
        );
    }

    #[test]
    fn a_leaf_inside_the_outer_span_must_pair() {
        // the first `c` is inside the match `[0, 5)`, but follows nothing
        let clause = near(
            near(term("a"), ProximityDistance::InOrder(3), term("b")),
            ProximityDistance::InOrder(0),
            term("c"),
        );
        assert_eq!(
            highlighted(&filter(vec![clause], &[]), &["a c x b c"]),
            "[a] c x [b] [c]"
        );
    }

    #[test]
    fn a_nested_match_inside_the_outer_span_must_pair() {
        // `b c` is inside the match `[0, 5)`, but `e` does not follow it
        let clause = near(
            ProximityClause::Clauses(vec![
                near(term("a"), ProximityDistance::InOrder(2), term("d")),
                near(term("b"), ProximityDistance::InOrder(0), term("c")),
            ]),
            ProximityDistance::InOrder(0),
            term("e"),
        );
        assert_eq!(
            highlighted(&filter(vec![clause], &[]), &["a b c d e"]),
            "[a] b c [d] [e]"
        );
    }

    #[test]
    fn values_are_apart_as_on_the_index() {
        // on the index: red 0, shoes 2, red 4, shoes 5
        let values = ["red", "shoes", "red shoes"];
        let clause = near(term("red"), ProximityDistance::AnyOrder(0), term("shoes"));
        assert_eq!(
            highlighted(&filter(vec![clause], &[]), &values),
            "red shoes [red] [shoes]"
        );
        // one token between the first two values on the index
        let clause = near(term("red"), ProximityDistance::InOrder(1), term("shoes"));
        assert_eq!(
            highlighted(&filter(vec![clause], &[]), &values),
            "[red] [shoes] [red] [shoes]"
        );
    }

    #[test]
    fn an_open_term_is_found_in_any_value() {
        let clause = near(term("x"), ProximityDistance::AnyOrder(0), term("y"));
        assert_eq!(
            highlighted(&filter(vec![clause], &["red"]), &["", "a", "red"]),
            " a [red]"
        );
    }

    #[test]
    fn a_regex_matches_its_index_expansions_only() {
        let regex = ProximityClause::Regex {
            pattern: Regex::new("sho.*").unwrap(),
            max_expansions: 1,
        };
        // on the index, the cap kept `shoes` alone
        let expansions = Expansions::from([(
            ("sho.*".to_string(), 1),
            HashSet::from(["shoes".to_string()]),
        )]);
        let field = filter_with(
            vec![near(regex, ProximityDistance::AnyOrder(2), term("red"))],
            expansions,
            &[],
        );
        assert_eq!(
            highlighted(&field, &["shoe shoes red"]),
            "shoe [shoes] [red]"
        );
    }

    #[test]
    fn a_regex_expands_by_its_cap() {
        // the same pattern with another cap expands to other terms
        let regex = ProximityClause::Regex {
            pattern: Regex::new("sho.*").unwrap(),
            max_expansions: 2,
        };
        let expansions = Expansions::from([(
            ("sho.*".to_string(), 1),
            HashSet::from(["shoes".to_string()]),
        )]);
        let field = filter_with(
            vec![near(regex, ProximityDistance::AnyOrder(2), term("red"))],
            expansions,
            &[],
        );
        assert_eq!(highlighted(&field, &["shoe shoes red"]), "shoe shoes red");
    }

    #[test]
    fn tokens_at_one_position_share_it() {
        // an n-gram tokenizer gives every gram of a value the same position
        let field = FieldFilter::new(
            Field::from_field_id(0),
            TextAnalyzer::from(NgramTokenizer::new(3, 3, false).unwrap()),
            vec![near(
                term("sho"),
                ProximityDistance::AnyOrder(0),
                term("hoe"),
            )],
            Expansions::new(),
            HashSet::new(),
        );
        assert_eq!(
            field.matches(&["shoes".to_string()]),
            Matches::from([
                (0, HashSet::from(["sho".to_string()])),
                (1, HashSet::from(["hoe".to_string()])),
            ])
        );
    }

    #[test]
    fn tokens_at_one_offset_are_told_apart() {
        // `ru` and `rus` both start at byte 0, and the clause matches `ru` only
        let analyzer = || TextAnalyzer::from(NgramTokenizer::prefix_only(2, 3).unwrap());
        let field = Field::from_field_id(0);
        let generator = SnippetGenerator::new(
            [("ru".to_string(), 1.0), ("rus".to_string(), 1.0)].into(),
            analyzer(),
            field,
            150,
        );
        let filter = FieldFilter::new(
            field,
            analyzer(),
            vec![term("ru")],
            Expansions::new(),
            HashSet::new(),
        );
        let highlighter = Highlighter::new(generator, vec![filter]);
        // a filter on the offset alone would keep `rus` too, and give `<b>rus</b>`
        assert_eq!(
            highlighter.snippet(&["rust".to_string()]).to_html(),
            "<b>ru</b>s"
        );
    }

    #[test]
    fn a_replayed_clause_matches_as_on_the_index() {
        use crate::query::proximity::spans::SpanSource;
        use tantivy::schema::{Schema, TEXT};
        use tantivy::{DocSet, Index, TERMINATED, TantivyDocument};

        let values = [
            "Red running shoes, and red boots: no red shoes here, not cheap shoes",
            "red",
            "shoes and red",
        ]
        .map(String::from);
        let mut schema = Schema::builder();
        let field = schema.add_text_field("body", TEXT);
        let index = Index::create_in_ram(schema.build());
        let mut writer = index
            .writer_with_num_threads::<TantivyDocument>(1, 50_000_000)
            .unwrap();
        let mut doc = TantivyDocument::new();
        for value in &values {
            doc.add_text(field, value);
        }
        writer.add_document(doc).unwrap();
        writer.commit().unwrap();
        let searcher = index.reader().unwrap().searcher();
        let segment = searcher.segment_reader(0);

        let regex = ProximityClause::Regex {
            pattern: Regex::new("sho.*").unwrap(),
            max_expansions: 1,
        };
        let clauses = vec![
            near(term("red"), ProximityDistance::AnyOrder(1), term("shoes")),
            near(term("red"), ProximityDistance::InOrder(0), term("shoes")),
            // across the gap between the first two values
            near(term("shoes"), ProximityDistance::InOrder(1), term("red")),
            not(term("shoes"), term("red"), Some(0), None),
            not(
                near(term("red"), ProximityDistance::AnyOrder(1), term("shoes")),
                term("no"),
                Some(0),
                None,
            ),
            not(term("shoes"), term("zzz"), None, None),
            near(
                regex.clone(),
                ProximityDistance::AnyOrder(2),
                ProximityClause::Clauses(vec![term("red"), term("cheap")]),
            ),
        ];
        let expansions = Expansions::from([(
            ("sho.*".to_string(), 1),
            regex
                .terms(field, Some(segment))
                .unwrap()
                .map(|term| term.into_owned())
                .collect(),
        )]);
        let analyzer = index.tokenizer_for_field(field).unwrap();
        let replay = FieldFilter::new(field, analyzer, clauses.clone(), expansions, HashSet::new());
        let tokens = replay.tokens(&values);

        for clause in &clauses {
            let mut source = SpanSource::build(field, segment, clause, false).unwrap();
            assert_ne!(source.doc(), TERMINATED, "{clause:?} should match");
            let replayed = replay.evaluate(clause, &tokens);
            assert_eq!(replayed.spans(), source.spans(), "{clause:?}");
        }
    }
}
