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

pub mod query;
mod spans;

pub use pdb::*;
#[pgrx::pg_schema]
mod pdb {
    use crate::api::Regex;
    use pgrx::{InOutFuncs, PostgresType, StringInfo};
    use serde::{Deserialize, Serialize};
    use std::borrow::Cow;
    use std::ffi::CStr;
    use tantivy::SegmentReader;
    use tantivy::schema::Field;

    #[derive(Debug, Clone, Eq, PartialEq, PostgresType, Serialize, Deserialize)]
    #[serde(rename_all = "snake_case")]
    #[inoutfuncs]
    pub enum ProximityClause {
        Uninitialized,
        Term(String),
        Regex {
            pattern: Regex,
            max_expansions: usize,
        },
        Clauses(Vec<ProximityClause>),
        Proximity {
            left: Box<ProximityClause>,
            distance: ProximityDistance,
            right: Box<ProximityClause>,
        },
        /// The matches of `include` that no match of `exclude` overlaps or comes close to.
        /// `pre_distance` and `post_distance` count the tokens allowed between an exclusion and
        /// the match, before and after it, like the distance of `##`; without one, only an
        /// overlapping exclusion counts on that side. An empty `exclude` removes nothing.
        Not {
            include: Box<ProximityClause>,
            exclude: Box<ProximityClause>,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            pre_distance: Option<u32>,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            post_distance: Option<u32>,
        },
    }

    impl InOutFuncs for ProximityClause {
        fn input(input: &CStr) -> Self
        where
            Self: Sized,
        {
            if let Ok(from_json) = serde_json::from_slice::<ProximityClause>(input.to_bytes()) {
                from_json
            } else {
                // assume it's just a string
                ProximityClause::Term(
                    input
                        .to_str()
                        .expect("input should be valid UTF8")
                        .to_string(),
                )
            }
        }

        fn output(&self, buffer: &mut StringInfo) {
            if let ProximityClause::Term(s) = self {
                buffer.push_str(s);
            } else {
                serde_json::to_writer(buffer, self).unwrap();
            }
        }
    }

    pub enum ProxTermStyle<'a> {
        Term(Cow<'a, str>),
        Regex(&'a Regex, usize),
    }

    impl<'a> ProxTermStyle<'a> {
        pub fn as_str(&self) -> &str {
            match self {
                ProxTermStyle::Term(term) => term.as_ref(),
                ProxTermStyle::Regex(regex, ..) => regex.as_str(),
            }
        }
    }

    impl ProximityClause {
        /// Whether this clause can stand as a query on its own, rather than only as an operand.
        pub fn is_query(&self) -> bool {
            matches!(
                self,
                ProximityClause::Proximity { .. } | ProximityClause::Not { .. }
            )
        }

        pub fn is_empty(&self) -> bool {
            match self {
                ProximityClause::Uninitialized => true,
                ProximityClause::Term(_) => false,
                ProximityClause::Regex { .. } => false,
                ProximityClause::Clauses(clauses) => {
                    clauses.is_empty() || clauses.iter().all(|clause| clause.is_empty())
                }
                ProximityClause::Proximity { left, right, .. } => {
                    left.is_empty() || right.is_empty()
                }
                // An empty exclusion removes nothing.
                ProximityClause::Not { include, .. } => include.is_empty(),
            }
        }

        /// Whether an operand is missing somewhere, like the right side of `'a' ##3`. Unlike
        /// [`Self::is_empty`], an empty array is complete.
        pub fn is_incomplete(&self) -> bool {
            match self {
                ProximityClause::Uninitialized => true,
                ProximityClause::Term(_) | ProximityClause::Regex { .. } => false,
                ProximityClause::Clauses(clauses) => clauses.iter().any(Self::is_incomplete),
                ProximityClause::Proximity { left, right, .. } => {
                    left.is_incomplete() || right.is_incomplete()
                }
                ProximityClause::Not {
                    include, exclude, ..
                } => include.is_incomplete() || exclude.is_incomplete(),
            }
        }

        /// Whether a regex decides which documents match. An exclusion only narrows its include,
        /// so the regexes of an exclusion do not count.
        pub fn matches_regex(&self) -> bool {
            match self {
                ProximityClause::Uninitialized | ProximityClause::Term(_) => false,
                ProximityClause::Regex { .. } => true,
                ProximityClause::Clauses(clauses) => clauses.iter().any(Self::matches_regex),
                ProximityClause::Proximity { left, right, .. } => {
                    left.matches_regex() || right.matches_regex()
                }
                ProximityClause::Not { include, .. } => include.matches_regex(),
            }
        }

        pub fn terms<'a>(
            &'a self,
            field: Field,
            segment_reader: Option<&'a SegmentReader>,
        ) -> tantivy::Result<impl Iterator<Item = ProxTermStyle<'a>>> {
            let iter: Box<dyn Iterator<Item = ProxTermStyle>> = match self {
                ProximityClause::Uninitialized => Box::new(std::iter::empty()),
                ProximityClause::Term(term) => Box::new(std::iter::once(ProxTermStyle::Term(
                    Cow::Borrowed(term.as_str()),
                ))),
                ProximityClause::Regex {
                    pattern,
                    max_expansions,
                } if segment_reader.is_none() => Box::new(std::iter::once(ProxTermStyle::Regex(
                    pattern,
                    *max_expansions,
                ))),
                ProximityClause::Regex {
                    pattern,
                    max_expansions,
                } => {
                    let segment_reader = segment_reader.unwrap();
                    let regex =
                        tantivy_fst::Regex::new(pattern.as_str()).unwrap_or_else(|e| panic!("{e}"));
                    let inverted_index = segment_reader.inverted_index(field)?;
                    let dict = inverted_index.terms();
                    let mut term_stream = dict
                        .search_with_state(regex)
                        .interruptible()
                        .into_stream()?;

                    // Only the first `max_expansions` terms of this segment's dictionary count.
                    let mut terms = Vec::new();
                    while terms.len() < *max_expansions
                        && let Some((bytes, ..)) = term_stream.next()
                    {
                        terms.push(ProxTermStyle::Term(Cow::Owned(
                            String::from_utf8_lossy(bytes).to_string(),
                        )));
                    }
                    Box::new(terms.into_iter())
                }
                ProximityClause::Clauses(clauses) => {
                    let iter = clauses
                        .iter()
                        .map(move |clause| clause.terms(field, segment_reader))
                        .collect::<tantivy::Result<Vec<_>>>()?;

                    Box::new(iter.into_iter().flatten())
                }
                ProximityClause::Proximity { left, right, .. } => Box::new(
                    left.terms(field, segment_reader)?
                        .chain(right.terms(field, segment_reader)?),
                ),
                // Only `include` scores and highlights.
                ProximityClause::Not { include, .. } => {
                    Box::new(include.terms(field, segment_reader)?)
                }
            };
            Ok(iter)
        }
    }

    #[derive(Debug, Copy, Clone, Eq, PartialEq, Serialize, Deserialize)]
    #[serde(rename_all = "snake_case")]
    pub enum ProximityDistance {
        InOrder(u32),
        AnyOrder(u32),
    }

    impl ProximityDistance {
        pub fn distance(&self) -> u32 {
            match self {
                ProximityDistance::InOrder(distance) => *distance,
                ProximityDistance::AnyOrder(distance) => *distance,
            }
        }

        pub fn in_order(&self) -> bool {
            matches!(self, ProximityDistance::InOrder(_))
        }
    }
}
