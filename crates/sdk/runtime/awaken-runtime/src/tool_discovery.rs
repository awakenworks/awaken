// @formal entrypoint tool.discovery_limit
//! Runtime-owned search, reveal state, and persistence for on-demand tool schemas.
//!
//! The stable contract carries only the authored presentation and boundary input.
//! Query interpretation and Run state are execution behavior, so they remain in
//! the application crate and cannot enlarge the extension-facing contract.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Bound;

use awaken_agent_contract::agent::state::{MergePolicy, Scope, StateKey};
use awaken_runtime_contract::resolved::{ToolDescriptor, ToolPresentation};
use awaken_tool_contract::ToolSearchLimit;
use serde::{Deserialize, Serialize};
use thiserror::Error;

const MAX_QUERY_CHARS: usize = 500;
const MAX_REGEX_CHARS: usize = 200;
const MAX_REGEX_STATES: usize = 256;

const BM25_K1: f64 = 1.2;
const BM25_B: f64 = 0.75;
const ID_FIELD_WEIGHT: f64 = 4.0;
const DESCRIPTION_FIELD_WEIGHT: f64 = 2.0;
const SCHEMA_FIELD_WEIGHT: f64 = 1.0;
const PLURAL_MATCH_DISCOUNT: f64 = 0.9;
const STEM_MATCH_DISCOUNT: f64 = 0.65;
const PREFIX_MATCH_DISCOUNT: f64 = 0.5;
const MIN_PREFIX_MATCH_LEN: usize = 3;
const EXACT_ID_BOOST: f64 = 20.0;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ToolSearchQuery {
    Select(Vec<String>),
    Regex(CompiledRegex),
    Keywords {
        raw_lower: String,
        terms: Vec<String>,
    },
}

impl ToolSearchQuery {
    pub(crate) fn parse(raw: &str) -> Result<Self, ToolSearchQueryError> {
        let query = raw.trim();
        if query.is_empty() {
            return Err(ToolSearchQueryError::Empty);
        }
        if query.chars().count() > MAX_QUERY_CHARS {
            return Err(ToolSearchQueryError::TooLong);
        }
        if let Some(selected) = query.strip_prefix("select:") {
            let mut seen = BTreeSet::new();
            let names = selected
                .split(',')
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .filter(|name| seen.insert((*name).to_owned()))
                .map(str::to_owned)
                .collect::<Vec<_>>();
            return (!names.is_empty())
                .then_some(Self::Select(names))
                .ok_or(ToolSearchQueryError::EmptySelection);
        }
        if let Some(pattern) = query.strip_prefix("regex:") {
            let pattern = pattern.trim();
            if pattern.is_empty() {
                return Err(ToolSearchQueryError::EmptyRegex);
            }
            if pattern.chars().count() > MAX_REGEX_CHARS {
                return Err(ToolSearchQueryError::RegexTooLong);
            }
            return CompiledRegex::parse(pattern).map(Self::Regex);
        }
        let mut seen = BTreeSet::new();
        let terms = tokenize_text(query)
            .into_iter()
            .filter(|term| seen.insert(term.clone()))
            .collect::<Vec<_>>();
        (!terms.is_empty())
            .then_some(Self::Keywords {
                raw_lower: query.to_lowercase(),
                terms,
            })
            .ok_or(ToolSearchQueryError::Empty)
    }
}

#[derive(Debug, Error, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ToolSearchQueryError {
    #[error("tool_search.query must not be empty")]
    Empty,
    #[error("tool_search.query must contain at most 500 characters")]
    TooLong,
    #[error("tool_search select query must contain at least one tool name")]
    EmptySelection,
    #[error("tool_search regex query must contain a non-empty pattern")]
    EmptyRegex,
    #[error("tool_search regex pattern must contain at most 200 characters")]
    RegexTooLong,
    #[error("invalid tool_search regex pattern: {0}")]
    InvalidRegex(&'static str),
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ToolDiscoveryState {
    revealed: BTreeMap<String, String>,
    /// Append-only discovery order of revealed canonical tool IDs so late
    /// reveals always append at the end of the tool catalog and preserve KV
    /// prompt-cache prefixes across steps and post-compaction rebuilds.
    #[serde(default)]
    order: Vec<String>,
}

impl ToolDiscoveryState {
    pub(crate) fn contains(&self, canonical_id: &str, descriptor_fingerprint: &str) -> bool {
        self.revealed
            .get(canonical_id)
            .is_some_and(|stored| stored == descriptor_fingerprint)
    }

    pub(crate) fn reveal(
        &mut self,
        canonical_id: impl Into<String>,
        descriptor_fingerprint: impl Into<String>,
    ) {
        let canonical = canonical_id.into();
        if !self.order.iter().any(|existing| existing == &canonical) {
            self.order.push(canonical.clone());
        }
        self.revealed
            .insert(canonical, descriptor_fingerprint.into());
    }

    pub(crate) fn discovery_rank(&self, canonical_id: &str) -> Option<usize> {
        self.order.iter().position(|id| id == canonical_id)
    }
}

pub(crate) struct ToolDiscoveryStateKey;

impl StateKey for ToolDiscoveryStateKey {
    const KEY: &'static str = "runtime.tool_discovery.v1";
    const SCOPE: Scope = Scope::Run;
    const MERGE: MergePolicy = MergePolicy::Disjoint;
    type Value = ToolDiscoveryState;
}

pub(crate) struct DiscoveredTool {
    pub(crate) canonical_id: String,
    pub(crate) descriptor: ToolDescriptor,
}

pub(crate) fn search_discoverable(
    presentation: &ToolPresentation,
    descriptors: &[ToolDescriptor],
    discovery: &ToolDiscoveryState,
    query: &ToolSearchQuery,
    requested_limit: Option<ToolSearchLimit>,
) -> Vec<DiscoveredTool> {
    let limit = requested_limit.map_or_else(
        || presentation.discovery().effective_max_results(),
        |value| usize::from(value.get()).min(presentation.discovery().effective_max_results()),
    );
    let candidates = presentation
        .present(descriptors)
        .discoverable
        .into_iter()
        .filter(|descriptor| {
            !discovery.contains(
                presentation.resolve(&descriptor.id),
                &descriptor.content_hash(),
            )
        })
        .collect::<Vec<_>>();
    match query {
        ToolSearchQuery::Select(selection) => {
            let by_id = candidates
                .iter()
                .map(|descriptor| (descriptor.id.as_str(), descriptor))
                .collect::<BTreeMap<_, _>>();
            selection
                .iter()
                .filter_map(|name| by_id.get(name.as_str()).copied())
                .take(limit)
                .map(|descriptor| DiscoveredTool {
                    canonical_id: presentation.resolve(&descriptor.id).to_owned(),
                    descriptor: descriptor.clone(),
                })
                .collect()
        }
        ToolSearchQuery::Regex(regex) => {
            let mut ranked = candidates
                .into_iter()
                .filter_map(|descriptor| {
                    let id_hit = regex.is_match(&descriptor.id);
                    let desc_hit = regex.is_match(&descriptor.description);
                    let score = u8::from(id_hit) * 2 + u8::from(desc_hit);
                    (score > 0).then_some((score, descriptor))
                })
                .collect::<Vec<_>>();
            ranked.sort_by(|(left_score, left), (right_score, right)| {
                right_score
                    .cmp(left_score)
                    .then_with(|| left.id.cmp(&right.id))
            });
            ranked
                .into_iter()
                .take(limit)
                .map(|(_, descriptor)| DiscoveredTool {
                    canonical_id: presentation.resolve(&descriptor.id).to_owned(),
                    descriptor,
                })
                .collect()
        }
        ToolSearchQuery::Keywords { raw_lower, terms } => rank_bm25(candidates, raw_lower, terms)
            .into_iter()
            .take(limit)
            .map(|descriptor| DiscoveredTool {
                canonical_id: presentation.resolve(&descriptor.id).to_owned(),
                descriptor,
            })
            .collect(),
    }
}

/// Split one alphanumeric segment on camelCase / PascalCase / acronym
/// boundaries (e.g., `createPullRequest` -> `["create", "pull", "request"]`,
/// `getHTTPResponse` -> `["get", "http", "response"]`).
fn split_camel_segment(segment: &str) -> Vec<String> {
    let chars: Vec<char> = segment.chars().collect();
    if chars.is_empty() {
        return Vec::new();
    }
    let mut parts = Vec::new();
    let mut start = 0;
    for i in 1..chars.len() {
        let prev = chars[i - 1];
        let curr = chars[i];
        let next = chars.get(i + 1).copied();
        let boundary = (!prev.is_uppercase() && curr.is_uppercase())
            || (prev.is_uppercase() && curr.is_uppercase() && next.is_some_and(char::is_lowercase));
        if boundary {
            parts.push(chars[start..i].iter().collect::<String>().to_lowercase());
            start = i;
        }
    }
    parts.push(chars[start..].iter().collect::<String>().to_lowercase());
    parts
}

/// Tokenize a tool or property identifier (`snake_case`, `camelCase`,
/// `PascalCase`, `kebab-case`, `mcp__server__tool_name`) into normalized
/// lowercase tokens while keeping compound forms for exact-segment matching.
///
/// Example: `mcp__github__createPullRequest` ->
/// `["mcp", "github", "create", "pull", "request", "createpullrequest", "mcp__github__createpullrequest"]`.
fn tokenize_identifier(id: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    for segment in id.split(|c: char| !c.is_alphanumeric()) {
        if segment.is_empty() {
            continue;
        }
        let sub_tokens = split_camel_segment(segment);
        let has_split = sub_tokens.len() > 1;
        let compound = segment.to_lowercase();
        tokens.extend(sub_tokens);
        if has_split {
            tokens.push(compound);
        }
    }
    let full = id.trim().to_lowercase();
    if !full.is_empty() && !tokens.iter().any(|token| token == &full) {
        tokens.push(full);
    }
    tokens
}

/// Tokenize free text or a keyword query into normalized lowercase tokens,
/// handling whitespace/punctuation as well as `snake_case`, `kebab-case`,
/// `camelCase`, `PascalCase`, and `mcp__server__tool` compound terms.
fn tokenize_text(text: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    for raw_word in text.split(|c: char| !c.is_alphanumeric() && c != '_' && c != '-') {
        let word = raw_word.trim_matches(|c: char| c == '_' || c == '-');
        if word.is_empty() {
            continue;
        }
        let mut word_tokens = Vec::new();
        for segment in word.split(|c: char| !c.is_alphanumeric()) {
            if segment.is_empty() {
                continue;
            }
            let sub_tokens = split_camel_segment(segment);
            let has_split = sub_tokens.len() > 1;
            let compound = segment.to_lowercase();
            word_tokens.extend(sub_tokens);
            if has_split {
                word_tokens.push(compound);
            }
        }
        let whole = word.to_lowercase();
        if !whole.is_empty() && !word_tokens.iter().any(|token| token == &whole) {
            word_tokens.push(whole);
        }
        tokens.extend(word_tokens);
    }
    tokens
}

/// Extract meaningful semantic tokens from a tool parameter JSON Schema
/// (property names, descriptions, titles, and string `const`/`enum` values),
/// deliberately skipping structural JSON Schema keywords (`type`, `object`,
/// `properties`, `required`, etc.).
fn collect_schema_tokens(value: &serde_json::Value, out: &mut Vec<String>) {
    let Some(object) = value.as_object() else {
        return;
    };
    for text_key in ["description", "title"] {
        if let Some(text) = object.get(text_key).and_then(serde_json::Value::as_str) {
            out.extend(tokenize_text(text));
        }
    }
    if let Some(constant) = object.get("const").and_then(serde_json::Value::as_str) {
        out.extend(tokenize_identifier(constant));
    }
    if let Some(values) = object.get("enum").and_then(serde_json::Value::as_array) {
        for item in values {
            if let Some(text) = item.as_str() {
                out.extend(tokenize_identifier(text));
            }
        }
    }
    if let Some(properties) = object
        .get("properties")
        .and_then(serde_json::Value::as_object)
    {
        for (prop_name, prop_schema) in properties {
            out.extend(tokenize_identifier(prop_name));
            collect_schema_tokens(prop_schema, out);
        }
    }
    for sub_key in ["items", "additionalProperties"] {
        if let Some(sub) = object.get(sub_key) {
            collect_schema_tokens(sub, out);
        }
    }
    for list_key in ["oneOf", "anyOf", "allOf"] {
        if let Some(list) = object.get(list_key).and_then(serde_json::Value::as_array) {
            for item in list {
                collect_schema_tokens(item, out);
            }
        }
    }
}

/// Lightweight deterministic ASCII plural normalization (`bookings` -> `booking`, `queries` -> `query`).
fn normalize_plural(token: &str) -> String {
    if !token.is_ascii() {
        return token.to_owned();
    }
    if token.len() > 5 && token.ends_with("ies") {
        return format!("{}y", &token[..token.len() - 3]);
    }
    if token.len() > 4 && token.ends_with("es") {
        return token[..token.len() - 2].to_owned();
    }
    if token.len() > 3 && token.ends_with('s') && !token.ends_with("ss") {
        return token[..token.len() - 1].to_owned();
    }
    token.to_owned()
}

/// Lightweight deterministic ASCII inflection stemmer for tool-discovery recall
/// (e.g. `bookings` -> `book`, `calculating` -> `calculat`, `queries` -> `query`).
fn light_stem(token: &str) -> String {
    let singular = normalize_plural(token);
    if !singular.is_ascii() {
        return singular;
    }
    for (suffix, replacement) in [("ing", ""), ("ied", "y"), ("er", ""), ("ed", "")] {
        if singular.len() > suffix.len() + 2 && singular.ends_with(suffix) {
            let root = &singular[..singular.len() - suffix.len()];
            return format!("{root}{replacement}");
        }
    }
    singular
}

struct FieldIndex {
    exact_tf: BTreeMap<String, usize>,
    plural_tf: BTreeMap<String, usize>,
    stem_tf: BTreeMap<String, usize>,
    len: usize,
}

impl FieldIndex {
    fn build(tokens: Vec<String>) -> Self {
        let len = tokens.len();
        let mut exact_tf = BTreeMap::new();
        let mut plural_tf = BTreeMap::new();
        let mut stem_tf = BTreeMap::new();
        for token in tokens {
            let plural = normalize_plural(&token);
            let stem = light_stem(&token);
            *exact_tf.entry(token).or_insert(0) += 1;
            *plural_tf.entry(plural).or_insert(0) += 1;
            *stem_tf.entry(stem).or_insert(0) += 1;
        }
        Self {
            exact_tf,
            plural_tf,
            stem_tf,
            len,
        }
    }

    fn term_weight(&self, term: &str, singular: &str, stem: &str) -> f64 {
        let exact = self.exact_tf.get(term).copied().unwrap_or(0) as f64;
        if exact > 0.0 {
            let prefix_hits = if term.len() >= MIN_PREFIX_MATCH_LEN {
                self.exact_tf
                    .range::<str, _>((Bound::Included(term), Bound::Unbounded))
                    .take_while(|(key, _)| key.starts_with(term))
                    .filter(|(key, _)| key.as_str() != term)
                    .map(|(_, count)| *count)
                    .sum::<usize>() as f64
            } else {
                0.0
            };
            return exact + PREFIX_MATCH_DISCOUNT * prefix_hits;
        }
        let plural = self.plural_tf.get(singular).copied().unwrap_or(0) as f64;
        if plural > 0.0 {
            return PLURAL_MATCH_DISCOUNT * plural;
        }
        let stemmed = self.stem_tf.get(stem).copied().unwrap_or(0) as f64;
        if stemmed > 0.0 {
            return STEM_MATCH_DISCOUNT * stemmed;
        }
        if term.len() < MIN_PREFIX_MATCH_LEN {
            return 0.0;
        }
        let prefix_hits = self
            .exact_tf
            .range::<str, _>((Bound::Included(term), Bound::Unbounded))
            .take_while(|(key, _)| key.starts_with(term))
            .map(|(_, count)| *count)
            .sum::<usize>() as f64;
        PREFIX_MATCH_DISCOUNT * prefix_hits
    }
}

struct IndexedCandidate {
    descriptor: ToolDescriptor,
    id_lower: String,
    id_index: FieldIndex,
    desc_index: FieldIndex,
    schema_index: FieldIndex,
    doc_len: f64,
}

impl IndexedCandidate {
    fn weighted_tf(&self, term: &str, singular: &str, stem: &str) -> f64 {
        self.id_index.term_weight(term, singular, stem) * ID_FIELD_WEIGHT
            + self.desc_index.term_weight(term, singular, stem) * DESCRIPTION_FIELD_WEIGHT
            + self.schema_index.term_weight(term, singular, stem) * SCHEMA_FIELD_WEIGHT
    }
}

fn rank_bm25(
    candidates: Vec<ToolDescriptor>,
    raw_lower: &str,
    terms: &[String],
) -> Vec<ToolDescriptor> {
    if candidates.is_empty() || terms.is_empty() {
        return Vec::new();
    }
    let indexed: Vec<IndexedCandidate> = candidates
        .into_iter()
        .map(|descriptor| {
            let id_lower = descriptor.id.to_lowercase();
            let id_index = FieldIndex::build(tokenize_identifier(&descriptor.id));
            let desc_index = FieldIndex::build(tokenize_text(&descriptor.description));
            let mut schema_tokens = Vec::new();
            collect_schema_tokens(&descriptor.parameters, &mut schema_tokens);
            let schema_index = FieldIndex::build(schema_tokens);
            let doc_len = (id_index.len as f64) * ID_FIELD_WEIGHT
                + (desc_index.len as f64) * DESCRIPTION_FIELD_WEIGHT
                + (schema_index.len as f64) * SCHEMA_FIELD_WEIGHT;
            IndexedCandidate {
                descriptor,
                id_lower,
                id_index,
                desc_index,
                schema_index,
                doc_len,
            }
        })
        .collect();

    let n = indexed.len() as f64;
    let avgdl = (indexed.iter().map(|doc| doc.doc_len).sum::<f64>() / n).max(1.0);

    let term_idfs: Vec<(&str, String, String, f64)> = terms
        .iter()
        .map(|term| {
            let singular = normalize_plural(term);
            let stem = light_stem(term);
            let df = indexed
                .iter()
                .filter(|doc| doc.weighted_tf(term, &singular, &stem) > 0.0)
                .count() as f64;
            let idf = if df > 0.0 {
                (1.0 + ((n - df + 0.5) / (df + 0.5))).ln()
            } else {
                0.0
            };
            (term.as_str(), singular, stem, idf)
        })
        .collect();

    let mut ranked: Vec<(f64, ToolDescriptor)> = indexed
        .into_iter()
        .filter_map(|doc| {
            let exact_id = doc.id_lower == raw_lower || terms.contains(&doc.id_lower);
            let mut score = if exact_id { EXACT_ID_BOOST } else { 0.0 };
            let length_norm = 1.0 - BM25_B + BM25_B * (doc.doc_len / avgdl);
            for (term, singular, stem, idf) in &term_idfs {
                if *idf <= 0.0 {
                    continue;
                }
                let tf = doc.weighted_tf(term, singular, stem);
                if tf > 0.0 {
                    score += *idf * (tf * (BM25_K1 + 1.0)) / (tf + BM25_K1 * length_norm);
                }
            }
            (score > 0.0).then_some((score, doc.descriptor))
        })
        .collect();

    ranked.sort_by(|(left_score, left), (right_score, right)| {
        right_score
            .total_cmp(left_score)
            .then_with(|| left.id.cmp(&right.id))
    });
    ranked
        .into_iter()
        .map(|(_, descriptor)| descriptor)
        .collect()
}

// ---------------------------------------------------------------------------
// Zero-dependency, linear-time Thompson NFA for bounded `regex:<pattern>`
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
enum ClassItem {
    Range(char, char),
    Digit,
    Word,
    Space,
}

impl ClassItem {
    fn matches(&self, ch: char) -> bool {
        match self {
            Self::Range(lo, hi) => (*lo..=*hi).contains(&ch),
            Self::Digit => ch.is_ascii_digit(),
            Self::Word => ch.is_alphanumeric() || ch == '_',
            Self::Space => ch.is_whitespace(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum CharMatcher {
    Any,
    Literal(char),
    Digit,
    Word,
    Space,
    Class {
        negated: bool,
        items: Vec<ClassItem>,
    },
}

impl CharMatcher {
    fn matches(&self, ch: char) -> bool {
        match self {
            Self::Any => ch != '\n',
            Self::Literal(expected) => ch == *expected,
            Self::Digit => ch.is_ascii_digit(),
            Self::Word => ch.is_alphanumeric() || ch == '_',
            Self::Space => ch.is_whitespace(),
            Self::Class { negated, items } => {
                let found = items.iter().any(|item| item.matches(ch));
                if *negated { !found } else { found }
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum NfaState {
    Match,
    StartAnchor { next: usize },
    EndAnchor { next: usize },
    Consume { matcher: CharMatcher, next: usize },
    Split { first: usize, second: usize },
    Jump { next: usize },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CompiledRegex {
    start: usize,
    states: Vec<NfaState>,
}

fn lower_char(ch: char) -> char {
    ch.to_lowercase().next().unwrap_or(ch)
}

struct RegexParser {
    chars: Vec<char>,
    pos: usize,
    states: Vec<NfaState>,
}

impl RegexParser {
    fn new(pattern: &str) -> Self {
        Self {
            chars: pattern.chars().collect(),
            pos: 0,
            states: Vec::new(),
        }
    }

    fn peek(&self) -> Option<char> {
        self.chars.get(self.pos).copied()
    }

    fn bump(&mut self) -> Option<char> {
        let ch = self.peek()?;
        self.pos += 1;
        Some(ch)
    }

    fn emit(&mut self, state: NfaState) -> Result<usize, ToolSearchQueryError> {
        if self.states.len() >= MAX_REGEX_STATES {
            return Err(ToolSearchQueryError::InvalidRegex(
                "pattern exceeds maximum complexity",
            ));
        }
        let id = self.states.len();
        self.states.push(state);
        Ok(id)
    }

    fn parse_expr(&mut self) -> Result<(usize, usize), ToolSearchQueryError> {
        let mut frag = self.parse_branch()?;
        while self.peek() == Some('|') {
            self.bump();
            let rhs = self.parse_branch()?;
            let start = self.emit(NfaState::Split {
                first: frag.0,
                second: rhs.0,
            })?;
            let exit = self.emit(NfaState::Jump { next: 0 })?;
            self.states[frag.1] = NfaState::Jump { next: exit };
            self.states[rhs.1] = NfaState::Jump { next: exit };
            frag = (start, exit);
        }
        Ok(frag)
    }

    fn parse_branch(&mut self) -> Result<(usize, usize), ToolSearchQueryError> {
        let mut acc: Option<(usize, usize)> = None;
        while let Some(ch) = self.peek() {
            if ch == '|' || ch == ')' {
                break;
            }
            let piece = self.parse_piece()?;
            acc = Some(match acc {
                None => piece,
                Some((start, end)) => {
                    self.states[end] = NfaState::Jump { next: piece.0 };
                    (start, piece.1)
                }
            });
        }
        match acc {
            Some(frag) => Ok(frag),
            None => {
                let empty = self.emit(NfaState::Jump { next: 0 })?;
                Ok((empty, empty))
            }
        }
    }

    fn parse_piece(&mut self) -> Result<(usize, usize), ToolSearchQueryError> {
        let (atom, is_anchor) = self.parse_atom()?;
        let Some(quant) = self.peek().filter(|c| matches!(c, '*' | '+' | '?')) else {
            return Ok(atom);
        };
        if is_anchor {
            return Err(ToolSearchQueryError::InvalidRegex(
                "cannot apply repetition quantifier to an anchor",
            ));
        }
        self.bump();
        // Accept optional non-greedy modifier (`*?`, `+?`, `??`); boolean match
        // semantics are identical. Reject chained quantifiers like `a**`.
        if self.peek() == Some('?') {
            self.bump();
        }
        if matches!(self.peek(), Some('*' | '+' | '?')) {
            return Err(ToolSearchQueryError::InvalidRegex(
                "unexpected consecutive repetition quantifier",
            ));
        }
        let exit = self.emit(NfaState::Jump { next: 0 })?;
        match quant {
            '*' => {
                let start = self.emit(NfaState::Split {
                    first: atom.0,
                    second: exit,
                })?;
                self.states[atom.1] = NfaState::Jump { next: start };
                Ok((start, exit))
            }
            '+' => {
                let loop_split = self.emit(NfaState::Split {
                    first: atom.0,
                    second: exit,
                })?;
                self.states[atom.1] = NfaState::Jump { next: loop_split };
                Ok((atom.0, exit))
            }
            '?' => {
                let start = self.emit(NfaState::Split {
                    first: atom.0,
                    second: exit,
                })?;
                self.states[atom.1] = NfaState::Jump { next: exit };
                Ok((start, exit))
            }
            _ => unreachable!("quantifier matched above"),
        }
    }

    fn parse_atom(&mut self) -> Result<((usize, usize), bool), ToolSearchQueryError> {
        let Some(ch) = self.bump() else {
            return Err(ToolSearchQueryError::InvalidRegex(
                "unexpected end of pattern",
            ));
        };
        match ch {
            '(' => {
                let frag = self.parse_expr()?;
                if self.bump() != Some(')') {
                    return Err(ToolSearchQueryError::InvalidRegex(
                        "unclosed grouping parenthesis",
                    ));
                }
                Ok((frag, false))
            }
            ')' => Err(ToolSearchQueryError::InvalidRegex(
                "unmatched closing parenthesis",
            )),
            '*' | '+' | '?' => Err(ToolSearchQueryError::InvalidRegex(
                "repetition quantifier has nothing to repeat",
            )),
            '^' => {
                let exit = self.emit(NfaState::Jump { next: 0 })?;
                let start = self.emit(NfaState::StartAnchor { next: exit })?;
                Ok(((start, exit), true))
            }
            '$' => {
                let exit = self.emit(NfaState::Jump { next: 0 })?;
                let start = self.emit(NfaState::EndAnchor { next: exit })?;
                Ok(((start, exit), true))
            }
            '.' => self.emit_consume(CharMatcher::Any).map(|f| (f, false)),
            '[' => self
                .parse_class()
                .and_then(|matcher| self.emit_consume(matcher))
                .map(|f| (f, false)),
            '\\' => {
                let matcher = self.parse_escape()?;
                self.emit_consume(matcher).map(|f| (f, false))
            }
            literal => self
                .emit_consume(CharMatcher::Literal(lower_char(literal)))
                .map(|f| (f, false)),
        }
    }

    fn emit_consume(
        &mut self,
        matcher: CharMatcher,
    ) -> Result<(usize, usize), ToolSearchQueryError> {
        let exit = self.emit(NfaState::Jump { next: 0 })?;
        let start = self.emit(NfaState::Consume {
            matcher,
            next: exit,
        })?;
        Ok((start, exit))
    }

    fn parse_escape(&mut self) -> Result<CharMatcher, ToolSearchQueryError> {
        let Some(escaped) = self.bump() else {
            return Err(ToolSearchQueryError::InvalidRegex(
                "trailing backslash in pattern",
            ));
        };
        Ok(match escaped {
            'd' => CharMatcher::Digit,
            'w' => CharMatcher::Word,
            's' => CharMatcher::Space,
            other => CharMatcher::Literal(lower_char(other)),
        })
    }

    fn parse_class(&mut self) -> Result<CharMatcher, ToolSearchQueryError> {
        let negated = if self.peek() == Some('^') {
            self.bump();
            true
        } else {
            false
        };
        let mut items = Vec::new();
        while let Some(ch) = self.peek() {
            if ch == ']' {
                self.bump();
                if items.is_empty() {
                    return Err(ToolSearchQueryError::InvalidRegex("empty character class"));
                }
                return Ok(CharMatcher::Class { negated, items });
            }
            let first = self.parse_class_atom()?;
            if let ClassAtom::Literal(lo) = first
                && self.peek() == Some('-')
                && self
                    .chars
                    .get(self.pos + 1)
                    .is_some_and(|&next| next != ']')
            {
                self.bump(); // consume '-'
                let ClassAtom::Literal(hi) = self.parse_class_atom()? else {
                    return Err(ToolSearchQueryError::InvalidRegex(
                        "invalid character class range",
                    ));
                };
                let lo = lower_char(lo);
                let hi = lower_char(hi);
                if lo > hi {
                    return Err(ToolSearchQueryError::InvalidRegex(
                        "character class range is out of order",
                    ));
                }
                items.push(ClassItem::Range(lo, hi));
            } else {
                items.push(match first {
                    ClassAtom::Literal(c) => {
                        let lc = lower_char(c);
                        ClassItem::Range(lc, lc)
                    }
                    ClassAtom::Digit => ClassItem::Digit,
                    ClassAtom::Word => ClassItem::Word,
                    ClassAtom::Space => ClassItem::Space,
                });
            }
        }
        Err(ToolSearchQueryError::InvalidRegex(
            "unclosed character class",
        ))
    }

    fn parse_class_atom(&mut self) -> Result<ClassAtom, ToolSearchQueryError> {
        let Some(ch) = self.bump() else {
            return Err(ToolSearchQueryError::InvalidRegex(
                "unclosed character class",
            ));
        };
        if ch == '\\' {
            let Some(escaped) = self.bump() else {
                return Err(ToolSearchQueryError::InvalidRegex(
                    "trailing backslash in character class",
                ));
            };
            Ok(match escaped {
                'd' => ClassAtom::Digit,
                'w' => ClassAtom::Word,
                's' => ClassAtom::Space,
                other => ClassAtom::Literal(other),
            })
        } else {
            Ok(ClassAtom::Literal(ch))
        }
    }
}

enum ClassAtom {
    Literal(char),
    Digit,
    Word,
    Space,
}

impl CompiledRegex {
    fn parse(raw: &str) -> Result<Self, ToolSearchQueryError> {
        // Matching is case-insensitive by default; strip a leading `(?i)` flag
        // if supplied by the caller.
        let pattern = raw.strip_prefix("(?i)").unwrap_or(raw);
        if pattern.is_empty() {
            return Err(ToolSearchQueryError::EmptyRegex);
        }
        let mut parser = RegexParser::new(pattern);
        let (start, exit) = parser.parse_expr()?;
        if parser.pos != parser.chars.len() {
            return Err(ToolSearchQueryError::InvalidRegex(
                "unmatched closing parenthesis",
            ));
        }
        parser.states[exit] = NfaState::Match;
        Ok(Self {
            start,
            states: parser.states,
        })
    }

    fn is_match(&self, haystack: &str) -> bool {
        let chars: Vec<char> = haystack.chars().flat_map(char::to_lowercase).collect();
        let num_states = self.states.len();
        let mut current = vec![false; num_states];
        let mut next = vec![false; num_states];
        let mut stack = Vec::with_capacity(num_states);

        for start_pos in 0..=chars.len() {
            current.fill(false);
            self.add_epsilon_closure(
                self.start,
                start_pos == 0,
                start_pos == chars.len(),
                &mut current,
                &mut stack,
            );
            if current
                .iter()
                .enumerate()
                .any(|(idx, &active)| active && matches!(self.states[idx], NfaState::Match))
            {
                return true;
            }
            for (offset, &ch) in chars[start_pos..].iter().enumerate() {
                next.fill(false);
                let pos_after = start_pos + offset + 1;
                let at_end = pos_after == chars.len();
                for (idx, &active) in current.iter().enumerate() {
                    if !active {
                        continue;
                    }
                    if let NfaState::Consume {
                        matcher,
                        next: target,
                    } = &self.states[idx]
                        && matcher.matches(ch)
                    {
                        self.add_epsilon_closure(*target, false, at_end, &mut next, &mut stack);
                    }
                }
                std::mem::swap(&mut current, &mut next);
                if current
                    .iter()
                    .enumerate()
                    .any(|(idx, &active)| active && matches!(self.states[idx], NfaState::Match))
                {
                    return true;
                }
                if !current.iter().any(|&active| active) {
                    break;
                }
            }
        }
        false
    }

    fn add_epsilon_closure(
        &self,
        state: usize,
        at_start: bool,
        at_end: bool,
        active: &mut [bool],
        stack: &mut Vec<usize>,
    ) {
        stack.clear();
        stack.push(state);
        while let Some(idx) = stack.pop() {
            if active[idx] {
                continue;
            }
            active[idx] = true;
            match self.states[idx] {
                NfaState::Jump { next } => stack.push(next),
                NfaState::Split { first, second } => {
                    stack.push(second);
                    stack.push(first);
                }
                NfaState::StartAnchor { next } if at_start => stack.push(next),
                NfaState::EndAnchor { next } if at_end => stack.push(next),
                NfaState::StartAnchor { .. }
                | NfaState::EndAnchor { .. }
                | NfaState::Consume { .. }
                | NfaState::Match => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use awaken_agent_contract::agent::state::Store;
    use awaken_runtime_contract::resolved::{
        ToolExposure, ToolExposurePolicy, ToolPresentationOverride,
    };

    fn descriptor(id: &str, description: &str) -> ToolDescriptor {
        ToolDescriptor::pinned(
            "test",
            id,
            description,
            serde_json::json!({"type":"object"}),
        )
    }

    fn descriptor_with_schema(
        id: &str,
        description: &str,
        schema: serde_json::Value,
    ) -> ToolDescriptor {
        ToolDescriptor::pinned("test", id, description, schema)
    }

    fn all_on_demand() -> ToolPresentation {
        ToolPresentation::default().with_exposure_policy(ToolExposurePolicy {
            rules: Vec::new(),
            default: ToolExposure::OnDemand,
        })
    }

    #[test]
    fn identifier_tokenizer_splits_mcp_camel_pascal_snake_and_kebab_cases() {
        assert_eq!(
            tokenize_identifier("mcp__github__createPullRequest"),
            vec![
                "mcp",
                "github",
                "create",
                "pull",
                "request",
                "createpullrequest",
                "mcp__github__createpullrequest",
            ]
        );
        assert_eq!(
            tokenize_identifier("getHTTPResponse"),
            vec!["get", "http", "response", "gethttpresponse"]
        );
        assert_eq!(
            tokenize_identifier("kebab-case-tool"),
            vec!["kebab", "case", "tool", "kebab-case-tool"]
        );
        assert_eq!(
            tokenize_identifier("create_issue"),
            vec!["create", "issue", "create_issue"]
        );
    }

    #[test]
    fn bm25_ranks_rare_terms_by_idf_and_respects_field_weights() {
        let presentation = all_on_demand();
        let catalog = [
            descriptor(
                "mcp__github__list_issues",
                "List items in GitHub repository",
            ),
            descriptor("mcp__github__list_repos", "List items in GitHub account"),
            descriptor("mcp__docs__list_pages", "List items in documentation"),
            descriptor("mcp__slack__list_channels", "List items in Slack workspace"),
            descriptor("mcp__jira__list_tickets", "List items in Jira project"),
            descriptor("mcp__billing__refund_invoice", "Refund a customer invoice"),
        ];

        // Rare term (`refund`, df=1) must outrank ubiquitous term (`list`, df=5).
        let query = ToolSearchQuery::parse("list refund").unwrap();
        let found = search_discoverable(&presentation, &catalog, &Default::default(), &query, None);
        assert_eq!(found[0].canonical_id, "mcp__billing__refund_invoice");

        // Field weight ordering: exact/id match > description match > schema match.
        let field_catalog = [
            descriptor_with_schema(
                "configure_hook",
                "Configure external integration",
                serde_json::json!({
                    "type": "object",
                    "properties": {
                        "webhookUrl": {
                            "type": "string",
                            "description": "Target callback endpoint"
                        }
                    }
                }),
            ),
            descriptor("notify_endpoint", "Send a webhook notification payload"),
            descriptor("register_webhook", "Register a callback target"),
        ];
        let webhook_query = ToolSearchQuery::parse("webhook").unwrap();
        let ranked = search_discoverable(
            &presentation,
            &field_catalog,
            &Default::default(),
            &webhook_query,
            None,
        );
        let ids: Vec<&str> = ranked.iter().map(|t| t.canonical_id.as_str()).collect();
        assert_eq!(
            ids,
            vec!["register_webhook", "notify_endpoint", "configure_hook"]
        );

        // CamelCase query finds snake_case / MCP camelCase tools accurately.
        let camel_catalog = [
            descriptor("mcp__github__create_issue", "Create a new issue"),
            descriptor("mcp__github__createPullRequest", "Open a pull request"),
        ];
        let camel_query = ToolSearchQuery::parse("create pull request").unwrap();
        let camel_found = search_discoverable(
            &presentation,
            &camel_catalog,
            &Default::default(),
            &camel_query,
            None,
        );
        assert_eq!(
            camel_found[0].canonical_id,
            "mcp__github__createPullRequest"
        );

        // JSON Schema structural boilerplate ("object", "properties") must not match.
        let boilerplate = ToolSearchQuery::parse("object properties").unwrap();
        assert!(
            search_discoverable(
                &presentation,
                &field_catalog,
                &Default::default(),
                &boilerplate,
                None,
            )
            .is_empty()
        );
    }

    #[test]
    fn regex_queries_match_linearly_and_validate_patterns() {
        let presentation = all_on_demand();
        let catalog = [
            descriptor("mcp__github__create_issue", "Create a GitHub issue"),
            descriptor("mcp__github__list_issues", "List GitHub issues"),
            descriptor("mcp__github__delete_repo", "Delete a repository"),
            descriptor("mcp__docs__search", "Search API docs"),
        ];

        let query = ToolSearchQuery::parse("regex:^mcp__github__(create|list)_.*issue").unwrap();
        let found = search_discoverable(&presentation, &catalog, &Default::default(), &query, None);
        let ids: Vec<&str> = found.iter().map(|t| t.canonical_id.as_str()).collect();
        assert_eq!(
            ids,
            vec!["mcp__github__create_issue", "mcp__github__list_issues"]
        );

        // Case-insensitive flag + character class + end anchor.
        let anchored = ToolSearchQuery::parse("regex:(?i)_[a-z]+$").unwrap();
        let anchored_found = search_discoverable(
            &presentation,
            &catalog,
            &Default::default(),
            &anchored,
            None,
        );
        assert_eq!(anchored_found.len(), 4);

        // Pathological nested quantifier finishes immediately in linear time.
        let redos = ToolSearchQuery::parse("regex:(a*)*b").unwrap();
        let long_a = [descriptor("aaaaaaaaaaaaaaaaaaaaaaaaaaaaac", "no match")];
        assert!(
            search_discoverable(&presentation, &long_a, &Default::default(), &redos, None)
                .is_empty()
        );

        // Validation errors on empty, oversized, or malformed patterns.
        assert_eq!(
            ToolSearchQuery::parse("regex:   "),
            Err(ToolSearchQueryError::EmptyRegex)
        );
        assert_eq!(
            ToolSearchQuery::parse("regex:(?i)"),
            Err(ToolSearchQueryError::EmptyRegex)
        );
        assert_eq!(
            ToolSearchQuery::parse(&format!("regex:{}", "a".repeat(201))),
            Err(ToolSearchQueryError::RegexTooLong)
        );
        for bad in [
            "regex:(unclosed",
            "regex:unmatched)",
            "regex:[abc",
            "regex:[z-a]",
            "regex:[]",
            "regex:*leading",
            "regex:a**",
            "regex:^+",
            "regex:trailing\\",
        ] {
            assert!(
                matches!(
                    ToolSearchQuery::parse(bad),
                    Err(ToolSearchQueryError::InvalidRegex(_))
                ),
                "expected InvalidRegex for {bad:?}"
            );
        }
    }

    #[test]
    fn parser_and_ranker_cover_exact_keyword_alias_limit_and_reveal_causes() {
        // Causal graph / decision table: C1 exact select contains duplicates;
        // C2 keyword matches alias/description/schema; C3 requested limit is one;
        // C4 a canonical fingerprint is already revealed. Effects: E1 selection
        // is ordered and deduplicated; E2 name outranks description/schema; E3
        // result count is bounded; E4 revealed tools never re-enter candidates.
        assert_eq!(
            ToolSearchQuery::parse("select:a, a, ,b").unwrap(),
            ToolSearchQuery::Select(vec!["a".into(), "b".into()])
        );
        assert_eq!(
            ToolSearchQuery::parse("select: , "),
            Err(ToolSearchQueryError::EmptySelection)
        );

        let presentation = ToolPresentation::from_overrides([(
            "mcp__github__issue".into(),
            ToolPresentationOverride {
                alias: Some("create_issue".into()),
                exposure: Some(ToolExposure::OnDemand),
                ..Default::default()
            },
        )]);
        let tools = [descriptor("mcp__github__issue", "GitHub issue")];
        let query = ToolSearchQuery::parse("github issue").unwrap();
        let found = search_discoverable(&presentation, &tools, &Default::default(), &query, None);
        assert_eq!(found[0].canonical_id, "mcp__github__issue", "C2=>E2");

        let mut revealed = ToolDiscoveryState::default();
        let presented = presentation.present(&tools).discoverable.remove(0);
        revealed.reveal("mcp__github__issue", presented.content_hash());
        assert!(
            search_discoverable(&presentation, &tools, &revealed, &query, None).is_empty(),
            "C4=>E4"
        );
    }

    #[test]
    fn reveal_state_is_idempotent_invalidates_on_descriptor_change_and_replays() {
        // Causal graph: C1 f1 is revealed; C2 f1 is replayed; C3 live descriptor
        // becomes f2; C4 typed State commands rebuild a fresh Store. Effects: E1
        // one fact remains; E2 f1 visible; E3 f2 hidden; E4 exact state recovers.
        let mut expected = ToolDiscoveryState::default();
        expected.reveal("a", "f1");
        expected.reveal("a", "f1");
        assert_eq!(expected.revealed.len(), 1, "C1+C2=>E1");
        assert!(expected.contains("a", "f1"), "C1=>E2");
        assert!(!expected.contains("a", "f2"), "C3=>E3");
        let store = Store::rebuild(&[ToolDiscoveryStateKey::write(&expected)]);
        assert_eq!(
            ToolDiscoveryStateKey::load(&store).unwrap(),
            expected,
            "C4=>E4"
        );
    }

    #[test]
    fn hybrid_bm25_recovers_stemmed_and_abbreviated_queries_while_preferring_exact() {
        let tools = [
            descriptor("calculate_mortgage", "calculate monthly mortgage payment"),
            descriptor("create_booking", "reserve hotel booking for traveler"),
            descriptor("book_exact", "exact book record lookup"),
        ];
        let pres = ToolPresentation::from_overrides(tools.iter().map(|tool| {
            (
                tool.id.clone(),
                ToolPresentationOverride {
                    exposure: Some(ToolExposure::OnDemand),
                    ..Default::default()
                },
            )
        }));

        let calc = search_discoverable(
            &pres,
            &tools,
            &Default::default(),
            &ToolSearchQuery::parse("calc").unwrap(),
            None,
        );
        assert_eq!(calc.len(), 1);
        assert_eq!(calc[0].canonical_id, "calculate_mortgage");

        let bookings = search_discoverable(
            &pres,
            &tools,
            &Default::default(),
            &ToolSearchQuery::parse("bookings").unwrap(),
            None,
        );
        assert_eq!(
            bookings.first().map(|t| t.canonical_id.as_str()),
            Some("create_booking")
        );

        let exact_book = search_discoverable(
            &pres,
            &tools,
            &Default::default(),
            &ToolSearchQuery::parse("book").unwrap(),
            None,
        );
        assert_eq!(exact_book[0].canonical_id, "book_exact");
    }
}
