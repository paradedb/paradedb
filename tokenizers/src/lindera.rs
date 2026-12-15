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

/*
 *
 * IMPORTANT NOTICE:
 * This file has been copied from Quickwit, an open source project, and is subject to the terms
 * and conditions of the GNU Affero General Public License (AGPL) version 3.0.
 * Please review the full licensing details at <http://www.gnu.org/licenses/>.
 * By using this file, you agree to comply with the AGPL v3.0 terms.
 *
 */
use lindera::analysis::character_filter::BoxCharacterFilter;
use lindera::analysis::character_filter::unicode_normalize::{
    UnicodeNormalizeCharacterFilter, UnicodeNormalizeKind,
};
use lindera::analysis::token_filter::BoxTokenFilter;
use lindera::analysis::token_filter::japanese_reading_form::JapaneseReadingFormTokenFilter;
use lindera::analysis::token_filter::korean_reading_form::KoreanReadingFormTokenFilter;
use lindera::analysis::tokenizer::Tokenizer as LinderaTokenizer;
use lindera::dictionary::load_dictionary;
use lindera::mode::Mode;
use lindera::token::Token as LinderaToken;
use once_cell::sync::{Lazy, OnceCell};
use std::sync::Arc;
use std::vec::IntoIter;
use tantivy::tokenizer::{Token, TokenStream, Tokenizer};

/// The set of configurable options that distinguish one cached Lindera
/// tokenizer from another. Each unique combination maps to a single lazily
/// built tokenizer instance per language (see [`LinderaOptions::index`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct LinderaOptions {
    keep_whitespace: bool,
    /// Apply Unicode NFKC normalization as a character filter, before
    /// segmentation.
    nfkc: bool,
    /// Replace each token's surface form with its dictionary reading form, as
    /// a token filter, after segmentation. Only meaningful for Japanese and
    /// Korean.
    reading_form: bool,
}

impl LinderaOptions {
    const fn new(keep_whitespace: bool, nfkc: bool, reading_form: bool) -> Self {
        Self {
            keep_whitespace,
            nfkc,
            reading_form,
        }
    }

    /// A dense index in `0..8` derived from the three boolean options, used to
    /// address the per-language tokenizer cache.
    const fn index(self) -> usize {
        (self.keep_whitespace as usize)
            | ((self.nfkc as usize) << 1)
            | ((self.reading_form as usize) << 2)
    }
}

/// Which reading-form token filter, if any, a language supports.
#[derive(Clone, Copy)]
enum ReadingForm {
    None,
    Japanese,
    Korean,
}

/// Build a Lindera tokenizer for `dictionary_uri`, appending the NFKC
/// character filter and the reading-form token filter when the corresponding
/// options are set.
fn build_lindera_tokenizer(
    dictionary_uri: &str,
    dictionary_name: &str,
    options: LinderaOptions,
    reading_form: ReadingForm,
) -> Arc<LinderaTokenizer> {
    let dictionary = load_dictionary(dictionary_uri)
        .unwrap_or_else(|_| panic!("Lindera `{dictionary_name}` dictionary must be present"));
    let mut tokenizer = LinderaTokenizer::new(
        lindera::segmenter::Segmenter::new(Mode::Normal, dictionary, None)
            .keep_whitespace(options.keep_whitespace),
    );

    if options.nfkc {
        tokenizer.append_character_filter(BoxCharacterFilter::from(
            UnicodeNormalizeCharacterFilter::new(UnicodeNormalizeKind::NFKC),
        ));
    }

    if options.reading_form {
        match reading_form {
            ReadingForm::None => {}
            ReadingForm::Japanese => {
                tokenizer.append_token_filter(BoxTokenFilter::from(
                    JapaneseReadingFormTokenFilter::new(),
                ));
            }
            ReadingForm::Korean => {
                tokenizer
                    .append_token_filter(BoxTokenFilter::from(KoreanReadingFormTokenFilter::new()));
            }
        }
    }

    Arc::new(tokenizer)
}

// One lazily built tokenizer per option combination per language. There are
// only three boolean options, so eight slots cover every combination.
static CMN_TOKENIZERS: Lazy<[OnceCell<Arc<LinderaTokenizer>>; 8]> =
    Lazy::new(|| std::array::from_fn(|_| OnceCell::new()));
static JPN_TOKENIZERS: Lazy<[OnceCell<Arc<LinderaTokenizer>>; 8]> =
    Lazy::new(|| std::array::from_fn(|_| OnceCell::new()));
static KOR_TOKENIZERS: Lazy<[OnceCell<Arc<LinderaTokenizer>>; 8]> =
    Lazy::new(|| std::array::from_fn(|_| OnceCell::new()));

fn chinese_tokenizer(options: LinderaOptions) -> &'static Arc<LinderaTokenizer> {
    CMN_TOKENIZERS[options.index()].get_or_init(|| {
        build_lindera_tokenizer(
            "embedded://cc-cedict",
            "cc-cedict",
            options,
            ReadingForm::None,
        )
    })
}

fn japanese_tokenizer(options: LinderaOptions) -> &'static Arc<LinderaTokenizer> {
    JPN_TOKENIZERS[options.index()].get_or_init(|| {
        build_lindera_tokenizer(
            "embedded://ipadic",
            "ipadic",
            options,
            ReadingForm::Japanese,
        )
    })
}

fn korean_tokenizer(options: LinderaOptions) -> &'static Arc<LinderaTokenizer> {
    KOR_TOKENIZERS[options.index()].get_or_init(|| {
        build_lindera_tokenizer("embedded://ko-dic", "ko-dic", options, ReadingForm::Korean)
    })
}

#[derive(Clone, Default)]
pub struct LinderaChineseTokenizer {
    options: LinderaOptions,
    token: Token,
}
impl LinderaChineseTokenizer {
    pub fn new(keep_whitespace: bool) -> Self {
        Self::with_options(keep_whitespace, false)
    }

    pub fn with_options(keep_whitespace: bool, nfkc: bool) -> Self {
        Self {
            // Chinese (cc-cedict) has no reading field, so reading_form is
            // always false here.
            options: LinderaOptions::new(keep_whitespace, nfkc, false),
            token: Default::default(),
        }
    }
}

#[derive(Clone, Default)]
pub struct LinderaJapaneseTokenizer {
    token: Token,
    options: LinderaOptions,
}
impl LinderaJapaneseTokenizer {
    pub fn new(keep_whitespace: bool) -> Self {
        Self::with_options(keep_whitespace, false, false)
    }

    pub fn with_options(keep_whitespace: bool, nfkc: bool, reading_form: bool) -> Self {
        Self {
            options: LinderaOptions::new(keep_whitespace, nfkc, reading_form),
            token: Default::default(),
        }
    }
}

#[derive(Clone, Default)]
pub struct LinderaKoreanTokenizer {
    options: LinderaOptions,
    token: Token,
}
impl LinderaKoreanTokenizer {
    pub fn new(keep_whitespace: bool) -> Self {
        Self::with_options(keep_whitespace, false, false)
    }

    pub fn with_options(keep_whitespace: bool, nfkc: bool, reading_form: bool) -> Self {
        Self {
            options: LinderaOptions::new(keep_whitespace, nfkc, reading_form),
            token: Default::default(),
        }
    }
}

// The dictionary-backed tokenizers are built on first use into process-wide slots, one per
// option combination. `preload` builds this tokenizer's slot ahead of time.
impl LinderaChineseTokenizer {
    pub fn preload(&self) {
        chinese_tokenizer(self.options);
    }
}

impl LinderaJapaneseTokenizer {
    pub fn preload(&self) {
        japanese_tokenizer(self.options);
    }
}

impl LinderaKoreanTokenizer {
    pub fn preload(&self) {
        korean_tokenizer(self.options);
    }
}

impl Tokenizer for LinderaChineseTokenizer {
    type TokenStream<'a> = MultiLanguageTokenStream<'a>;

    fn token_stream<'a>(&'a mut self, text: &'a str) -> Self::TokenStream<'a> {
        if text.trim().is_empty() {
            return MultiLanguageTokenStream::Empty;
        }

        let tokenizer = chinese_tokenizer(self.options);

        let lindera_token_stream = LinderaTokenStream {
            tokens: tokenizer
                .tokenize(text)
                .expect("Lindera Chinese tokenizer failed")
                .into_iter(),
            token: &mut self.token,
        };

        MultiLanguageTokenStream::Lindera(lindera_token_stream)
    }
}

impl Tokenizer for LinderaJapaneseTokenizer {
    type TokenStream<'a> = MultiLanguageTokenStream<'a>;

    fn token_stream<'a>(&'a mut self, text: &'a str) -> Self::TokenStream<'a> {
        if text.trim().is_empty() {
            return MultiLanguageTokenStream::Empty;
        }

        let tokenizer = japanese_tokenizer(self.options);

        let lindera_token_stream = LinderaTokenStream {
            tokens: tokenizer
                .tokenize(text)
                .expect("Lindera Japanese tokenizer failed")
                .into_iter(),
            token: &mut self.token,
        };

        MultiLanguageTokenStream::Lindera(lindera_token_stream)
    }
}

impl Tokenizer for LinderaKoreanTokenizer {
    type TokenStream<'a> = MultiLanguageTokenStream<'a>;

    fn token_stream<'a>(&'a mut self, text: &'a str) -> Self::TokenStream<'a> {
        if text.trim().is_empty() {
            return MultiLanguageTokenStream::Empty;
        }

        let tokenizer = korean_tokenizer(self.options);

        let lindera_token_stream = LinderaTokenStream {
            tokens: tokenizer
                .tokenize(text)
                .expect("Lindera Korean tokenizer failed")
                .into_iter(),
            token: &mut self.token,
        };

        MultiLanguageTokenStream::Lindera(lindera_token_stream)
    }
}

pub enum MultiLanguageTokenStream<'a> {
    Empty,
    Lindera(LinderaTokenStream<'a>),
}

pub struct LinderaTokenStream<'a> {
    pub tokens: IntoIter<LinderaToken<'a>>,
    pub token: &'a mut Token,
}

impl TokenStream for MultiLanguageTokenStream<'_> {
    fn advance(&mut self) -> bool {
        match self {
            MultiLanguageTokenStream::Empty => false,
            MultiLanguageTokenStream::Lindera(tokenizer) => tokenizer.advance(),
        }
    }

    fn token(&self) -> &Token {
        match self {
            MultiLanguageTokenStream::Empty => {
                panic!("Cannot call token() on an empty token stream.")
            }
            MultiLanguageTokenStream::Lindera(tokenizer) => tokenizer.token(),
        }
    }

    fn token_mut(&mut self) -> &mut Token {
        match self {
            MultiLanguageTokenStream::Empty => {
                panic!("Cannot call token_mut() on an empty token stream.")
            }
            MultiLanguageTokenStream::Lindera(tokenizer) => tokenizer.token_mut(),
        }
    }
}

impl TokenStream for LinderaTokenStream<'_> {
    fn advance(&mut self) -> bool {
        let Some(token) = self.tokens.next() else {
            return false;
        };
        self.token.text = token.surface.to_string();
        self.token.offset_from = token.byte_start;
        self.token.offset_to = token.byte_end;
        self.token.position = token.position;
        self.token.position_length = token.position_length;

        true
    }

    fn token(&self) -> &Token {
        self.token
    }

    fn token_mut(&mut self) -> &mut Token {
        self.token
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rstest::*;
    use tantivy::tokenizer::{Token, TokenStream, Tokenizer};

    fn test_helper<T: Tokenizer>(tokenizer: &mut T, text: &str) -> Vec<Token> {
        let mut token_stream = tokenizer.token_stream(text);
        let mut tokens: Vec<Token> = vec![];
        while token_stream.advance() {
            tokens.push(token_stream.token().clone());
        }
        tokens
    }

    #[rstest]
    #[case::chinese(
        LinderaChineseTokenizer::new,
        chinese_tokenizer,
        "北京 上海，搜索引擎。"
    )]
    #[case::japanese(
        LinderaJapaneseTokenizer::new,
        japanese_tokenizer,
        "東京 大阪、検索エンジン。"
    )]
    #[case::korean(LinderaKoreanTokenizer::new, korean_tokenizer, "서울 부산, 검색 엔진.")]
    fn test_lindera_token_stream_preserves_metadata<T: Tokenizer>(
        #[case] make_tokenizer: fn(bool) -> T,
        #[case] source: fn(LinderaOptions) -> &'static Arc<LinderaTokenizer>,
        #[case] text: &str,
        #[values(false, true)] keep_whitespace: bool,
    ) {
        let expected = source(LinderaOptions::new(keep_whitespace, false, false))
            .tokenize(text)
            .unwrap();
        let mut tokenizer = make_tokenizer(keep_whitespace);
        let mut stream = tokenizer.token_stream(text);

        for expected_token in &expected {
            assert!(stream.advance());
            let actual = stream.token();
            assert_eq!(actual.text, expected_token.surface.as_ref());
            assert_eq!(actual.offset_from, expected_token.byte_start);
            assert_eq!(actual.offset_to, expected_token.byte_end);
            assert_eq!(actual.position, expected_token.position);
            assert_eq!(actual.position_length, expected_token.position_length);
        }
        assert!(!stream.advance());
        assert!(!stream.advance());
    }

    #[rstest]
    #[case::chinese(LinderaChineseTokenizer::default(), "北京 上海。")]
    #[case::japanese(LinderaJapaneseTokenizer::default(), "東京 大阪。")]
    #[case::korean(LinderaKoreanTokenizer::default(), "서울 부산.")]
    fn test_lindera_tokenizer_reuse_after_partial_stream<T: Tokenizer + Clone>(
        #[case] mut tokenizer: T,
        #[case] text: &str,
    ) {
        let expected = test_helper(&mut tokenizer.clone(), text);
        let partial_text = text.repeat(2);
        assert!(test_helper(&mut tokenizer.clone(), &partial_text).len() > 5);
        {
            let mut stream = tokenizer.token_stream(&partial_text);
            for _ in 0..5 {
                assert!(stream.advance());
            }
        }
        assert!(test_helper(&mut tokenizer, " \t\n").is_empty());
        assert_eq!(test_helper(&mut tokenizer, text), expected);
    }

    // Run explicitly to compare token-stream consumption independently of
    // dictionary loading and segmentation. Avoid a wall-clock assertion in CI.
    #[test]
    #[ignore = "manual token-stream scaling benchmark; run with --release --ignored --nocapture"]
    fn benchmark_lindera_token_stream_scaling() {
        use std::hint::black_box;
        use std::time::Instant;

        let mut tokenizer = LinderaChineseTokenizer::new(false);
        let _ = test_helper(&mut tokenizer, "北京");
        for repetitions in [2_000, 4_000, 8_000] {
            let text = "北京 上海 广州 深圳。".repeat(repetitions);
            let started = Instant::now();
            let mut stream = tokenizer.token_stream(&text);
            let segmentation = started.elapsed();
            let started = Instant::now();
            let mut count = 0;
            while stream.advance() {
                black_box(stream.token());
                count += 1;
            }
            let consumption = started.elapsed();
            assert!(count > 0);
            eprintln!(
                "bytes={}, tokens={count}, segmentation={segmentation:?}, consumption={consumption:?}",
                text.len()
            );
        }
    }

    #[rstest]
    #[case(LinderaChineseTokenizer::new(true), 19)]
    #[case(LinderaChineseTokenizer::new(false), 18)]
    fn test_lindera_chinese_tokenizer(
        #[case] mut tokenizer: LinderaChineseTokenizer,
        #[case] expected_token_count: usize,
    ) {
        let tokens = test_helper(
            &mut tokenizer,
            "地址1，包含無效的字元 (包括符號與不標準的asci阿爾發字元",
        );
        // With keep_whitespace=true (backward compatible behavior), whitespace is included as a token
        assert_eq!(tokens.len(), expected_token_count);
        {
            let token = &tokens[0];
            assert_eq!(token.text, "地址");
            assert_eq!(token.offset_from, 0);
            assert_eq!(token.offset_to, 6);
            assert_eq!(token.position, 0);
            assert_eq!(token.position_length, 1);
        }
    }

    #[rstest]
    #[case(LinderaJapaneseTokenizer::new(true), 8)]
    #[case(LinderaJapaneseTokenizer::new(false), 7)]
    fn test_lindera_japanese_tokenizer(
        #[case] mut tokenizer: LinderaJapaneseTokenizer,
        #[case] expected_token_count: usize,
    ) {
        let tokens = test_helper(&mut tokenizer, "すもも もももももものうち");
        assert_eq!(tokens.len(), expected_token_count);
        {
            let token = &tokens[0];
            assert_eq!(token.text, "すもも");
            assert_eq!(token.offset_from, 0);
            assert_eq!(token.offset_to, 9);
            assert_eq!(token.position, 0);
            assert_eq!(token.position_length, 1);
        }
    }

    #[rstest]
    #[case(LinderaKoreanTokenizer::new(true), 11)]
    #[case(LinderaKoreanTokenizer::new(false), 8)]
    fn test_lindera_korean_tokenizer(
        #[case] mut tokenizer: LinderaKoreanTokenizer,
        #[case] expected_token_count: usize,
    ) {
        // With keep_whitespace=true (backward compatible behavior), whitespace is included as tokens
        let tokens = test_helper(&mut tokenizer, "일본입니다. 매우 멋진 단어입니다.");
        assert_eq!(tokens.len(), expected_token_count);
        {
            let token = &tokens[0];
            assert_eq!(token.text, "일본");
            assert_eq!(token.offset_from, 0);
            assert_eq!(token.offset_to, 6);
            assert_eq!(token.position, 0);
            assert_eq!(token.position_length, 1);
        }
    }

    fn token_texts<T: Tokenizer>(tokenizer: &mut T, text: &str) -> Vec<String> {
        test_helper(tokenizer, text)
            .iter()
            .map(|token| token.text.clone())
            .collect()
    }

    // NFKC is a character filter that runs before segmentation. Enabling it
    // normalizes full-width compatibility characters (e.g. "ＡＢＣ１２３") to
    // their canonical half-width forms, which then also changes how they
    // segment. The OFF/ON comparison proves the option is not a no-op.
    #[rstest]
    fn test_lindera_japanese_tokenizer_with_nfkc() {
        let input = "ＡＢＣ１２３";

        let mut off = LinderaJapaneseTokenizer::with_options(false, false, false);
        let off_tokens = token_texts(&mut off, input);
        assert_eq!(off_tokens, vec!["ＡＢＣ", "１", "２", "３"]);

        let mut on = LinderaJapaneseTokenizer::with_options(false, true, false);
        let on_tokens = token_texts(&mut on, input);
        assert_eq!(on_tokens, vec!["ABC", "123"]);

        assert_ne!(
            off_tokens, on_tokens,
            "nfkc must change the token stream; otherwise the option is a no-op"
        );
    }

    // The Japanese reading-form token filter runs after segmentation and
    // replaces each recognized token's surface form with its IPADIC reading
    // (katakana). "日本語" -> "ニホンゴ".
    #[rstest]
    fn test_lindera_japanese_tokenizer_with_reading_form() {
        let input = "日本語";

        let mut off = LinderaJapaneseTokenizer::with_options(false, false, false);
        let off_tokens = token_texts(&mut off, input);
        assert_eq!(off_tokens, vec!["日本語"]);

        let mut on = LinderaJapaneseTokenizer::with_options(false, false, true);
        let on_tokens = token_texts(&mut on, input);
        assert_eq!(on_tokens, vec!["ニホンゴ"]);

        assert_ne!(
            off_tokens, on_tokens,
            "reading_form must change the token stream; otherwise the option is a no-op"
        );
    }

    // The Korean reading-form token filter replaces Hanja (Chinese-character)
    // tokens with their ko-dic Hangul reading. "韓國" -> "한국".
    #[rstest]
    fn test_lindera_korean_tokenizer_with_reading_form() {
        let input = "韓國";

        let mut off = LinderaKoreanTokenizer::with_options(false, false, false);
        let off_tokens = token_texts(&mut off, input);
        assert_eq!(off_tokens, vec!["韓國"]);

        let mut on = LinderaKoreanTokenizer::with_options(false, false, true);
        let on_tokens = token_texts(&mut on, input);
        assert_eq!(on_tokens, vec!["한국"]);

        assert_ne!(
            off_tokens, on_tokens,
            "reading_form must change the token stream; otherwise the option is a no-op"
        );
    }

    // An unknown word has no reading to substitute: its details come from
    // `unk.def`, where every field past the part of speech is the placeholder
    // `*`. reading_form has to leave those tokens alone, or every
    // out-of-vocabulary token indexes as an asterisk.
    #[rstest]
    fn test_lindera_japanese_reading_form_keeps_unknown_words() {
        let input = "ParadeDB は Postgres 用の検索エンジンです。";

        let mut tokenizer = LinderaJapaneseTokenizer::with_options(false, false, true);
        let tokens = token_texts(&mut tokenizer, input);

        // Known words read as katakana; the three IPADIC does not know survive.
        assert_eq!(
            tokens,
            vec![
                "ParadeDB",
                "ハ",
                "Postgres",
                "ヨウ",
                "ノ",
                "ケンサク",
                "エンジン",
                "デス",
                "。"
            ]
        );
        assert!(
            !tokens.iter().any(|token| token == "*"),
            "reading_form substituted the `*` placeholder: {tokens:?}"
        );
    }

    // The same placeholder reaches known words too: ko-dic has entries for
    // punctuation like `,` and `!` that carry no reading, and `details` is
    // padded to the schema width with `*`. An absent reading has to leave the
    // surface form alone just as an unknown word does.
    #[rstest]
    fn test_lindera_korean_reading_form_keeps_unknown_words() {
        let input = "한국어 검색 엔진 ParadeDB, 버전 0.25.1 출시!";

        let mut tokenizer = LinderaKoreanTokenizer::with_options(false, false, true);
        let tokens = token_texts(&mut tokenizer, input);

        assert_eq!(
            tokens,
            vec![
                "한국어",
                "검색",
                "엔진",
                "ParadeDB",
                ",",
                "버전",
                "0",
                ".",
                "25",
                ".",
                "1",
                "출시",
                "!",
            ]
        );
        assert!(
            !tokens.iter().any(|token| token == "*"),
            "reading_form substituted the `*` placeholder: {tokens:?}"
        );
    }

    #[rstest]
    fn test_lindera_chinese_tokenizer_with_empty_string() {
        let mut tokenizer = LinderaChineseTokenizer::default();
        {
            let tokens = test_helper(&mut tokenizer, "");
            assert_eq!(tokens.len(), 0);
        }
        {
            let tokens = test_helper(&mut tokenizer, "    ");
            assert_eq!(tokens.len(), 0);
        }
    }

    #[rstest]
    fn test_japanese_tokenizer_with_empty_string() {
        let mut tokenizer = LinderaJapaneseTokenizer::default();
        {
            let tokens = test_helper(&mut tokenizer, "");
            assert_eq!(tokens.len(), 0);
        }
        {
            let tokens = test_helper(&mut tokenizer, "    ");
            assert_eq!(tokens.len(), 0);
        }
    }

    #[rstest]
    fn test_korean_tokenizer_with_empty_string() {
        let mut tokenizer = LinderaKoreanTokenizer::default();
        {
            let tokens = test_helper(&mut tokenizer, "");
            assert_eq!(tokens.len(), 0);
        }
        {
            let tokens = test_helper(&mut tokenizer, "    ");
            assert_eq!(tokens.len(), 0);
        }
    }
}
