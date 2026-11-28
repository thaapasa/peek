//! Text-search primitives shared by the interactive search feature.
//!
//! Pure pieces, no per-mode state:
//! - [`SearchQuery`] is the one compiled matching primitive — literal
//!   substring (default) or regex, built once per scan. Every searchable
//!   view runs against it, so regex reaches new file types for free.
//! - [`smart_case_sensitive`] resolves smart-case from a query string.
//! - [`find_matches`] locates non-overlapping query occurrences in a line.
//! - [`overlay_matches`] paints match backgrounds onto an already
//!   ANSI-styled line.
//! - [`SearchState`] holds the result of a scan — every match plus the
//!   `n`/`p` cursor — and the helpers a mode needs to render and
//!   navigate it. Shared by every searchable view.
//! - [`SearchTarget`] is what `Mode::set_search` returns — `Owned` for
//!   modes that handle their own scroll, `ScrollTo(line)` for flat
//!   modes that hand the scroll target back to the caller.
//!
//! Match positions are byte offsets into *raw* (un-styled) line text;
//! `overlay_matches` is the one place that bridges raw offsets to the
//! escape-interleaved styled string.
//!
//! ## Standard per-mode caller pattern
//!
//! Searchable modes carry their own `search: Option<SearchState>` and
//! repeat three small shapes inside `Mode::handle` / `status_segments`:
//!
//! ```ignore
//! // handle:
//! Action::Next => { self.step_match(1);  Handled::Yes }
//! Action::Prev => { self.step_match(-1); Handled::Yes }
//! Action::Back if self.search.is_some() => { self.search = None; Handled::Yes }
//!
//! // status_segments:
//! if let Some(s) = &self.search { segs.push(s.status_segment(theme)); }
//! ```
//!
//! Not lifted into a shared helper on purpose. Two reasons:
//!
//! - **Borrow conflict.** A `search_handle(action, &mut self.search, |d| self.step_match(d))`
//!   helper needs `&mut self.search` *and* `&mut self` (via the closure
//!   that calls `step_match`) at the same time. The compiler rejects
//!   it, and reshaping `step_match` to take the search-state by
//!   parameter pushes the reveal logic (jump_to_line, horizontal pan,
//!   viewport clamp) up to the call site — every mode reveals
//!   differently, so the per-mode method is the right home.
//!
//! - **Indirection cost.** A `classify(action) -> SearchOp` enum would
//!   collapse the three arms into one match against a wrapper enum.
//!   Saves ~5 lines per mode (~20 total) at the cost of an enum hop
//!   that readers have to chase to know which arms fire. Per-arm
//!   bodies are already self-documenting at the call site; the
//!   indirection trade is net-negative for readability.
//!
//! `step_match` itself stays per-mode (reveal logic differs). The
//! shared pieces — [`SearchState`], `step`, `first_line`,
//! [`overlay_matches`], [`reveal_h_scroll`], [`status_segment`] — cover
//! everything that *can* be deduplicated without a helper that's worse
//! than the duplication.

use std::ops::Range;

use peek_theme::{ActiveStyle, PeekTheme, Sgr, scan};
use regex::Regex;
use syntect::highlighting::Color;

/// Hard cap on collected search matches. A pathological query (a single
/// common letter in a huge file) would otherwise build an unbounded
/// `Vec`; past the cap the scan stops, the count reflects the cap, and
/// the state reports [`SearchState::truncated`].
pub const MAX_MATCHES: usize = 100_000;

/// Byte budget for a search scan over a *streaming* source —
/// ContentMode's raw branch and `RowsTableMode`'s record walk, the two
/// searchable views whose data isn't already behind a size cap. Without
/// it every `/`-Enter walks the whole file, so a zero-hit query on a
/// multi-GB log or CSV pays seconds of frozen UI per query. 256 MB
/// keeps the worst case around a second; matches past the budget aren't
/// found, which the status line (`+` / `partial scan`) and a warning
/// surface honestly. In-memory scans (rendered views, listings, pretty
/// text) are bounded by their own caps and don't need this.
pub const SEARCH_SCAN_MAX_BYTES: u64 = peek_io::limits::BULK_WALK_BYTES;

/// Outcome of `Mode::set_search` — tells the caller whether the mode
/// already scrolled to the first match itself, or hands back a line for
/// the caller's scroll bookkeeping.
///
/// Replaces an earlier `Option<usize>` shape whose semantics depended on
/// `Mode::owns_scroll()`: the same `Some(n)` meant "scroll here" for
/// flat modes and "ignored" for owns-scroll modes, so an owns-scroll
/// mode silently returning a line was a latent contract violation.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum SearchTarget {
    /// Mode handled the scroll (or had no work to do — query cleared,
    /// no matches in an owns-scroll mode). Caller does nothing.
    Owned,
    /// First match is on this line; caller should scroll to it. Only
    /// returned by flat modes that delegate viewport positioning.
    ScrollTo(usize),
}

/// Smart-case rule: a query with any uppercase character searches
/// case-sensitively; an all-lowercase query searches case-insensitively.
pub fn smart_case_sensitive(query: &str) -> bool {
    query.chars().any(|c| c.is_uppercase())
}

/// Locate every non-overlapping occurrence of `query` in `haystack`,
/// left-to-right, as byte ranges into `haystack`.
///
/// Case-insensitive matching folds ASCII letters only and compares
/// byte-for-byte, so the returned ranges are always exact byte spans of
/// `haystack` (folding never changes UTF-8 length). An empty query, or a
/// query longer than the haystack, yields no matches.
pub fn find_matches(haystack: &str, query: &str, sensitive: bool) -> Vec<Range<usize>> {
    if query.is_empty() || query.len() > haystack.len() {
        return Vec::new();
    }
    let mut out = Vec::new();
    if sensitive {
        let mut start = 0;
        while let Some(rel) = haystack[start..].find(query) {
            let at = start + rel;
            out.push(at..at + query.len());
            start = at + query.len();
        }
    } else {
        let hb = haystack.as_bytes();
        let qb = query.as_bytes();
        let qlen = qb.len();
        let mut i = 0;
        while i + qlen <= hb.len() {
            if haystack.is_char_boundary(i)
                && hb[i..i + qlen]
                    .iter()
                    .zip(qb)
                    .all(|(x, y)| x.eq_ignore_ascii_case(y))
            {
                out.push(i..i + qlen);
                i += qlen;
            } else {
                i += 1;
            }
        }
    }
    out
}

/// A compiled search query — the one matching primitive every searchable
/// view runs against. Built once per scan (never per line), then handed
/// to each line via [`find`](Self::find). Keeping match logic behind this
/// one type is why regex reaches every file type for free: the scan sites
/// ([`SearchState::scan_capped`] and the table view's record walk) name
/// `SearchQuery`, not a literal-vs-regex branch, so a new mode that scans
/// through them inherits both engines unchanged.
///
/// The `Literal` arm is the zero-surprise default (plain substring, no
/// metacharacters) and defers to [`find_matches`]; `Regex` wraps a
/// compiled [`regex::Regex`]. Both honour smart-case.
pub enum SearchQuery {
    /// Plain substring match. `sensitive` is resolved from the query by
    /// [`smart_case_sensitive`] at compile time.
    Literal { query: String, sensitive: bool },
    /// Regular-expression match (linear-time `regex` engine — no
    /// catastrophic backtracking on a hostile pattern).
    Regex(Regex),
}

impl SearchQuery {
    /// Compile a query string. `regex` selects the engine: a literal
    /// substring (default) or a regular expression. Both honour
    /// smart-case — any uppercase character in the query forces a
    /// case-sensitive match. A malformed regex returns the compile error
    /// for the caller to surface; the literal path never fails.
    ///
    /// Case-fold breadth differs by engine, deliberately: the literal arm
    /// ([`find_matches`]) folds ASCII only, while the regex arm folds
    /// Unicode. So a lowercase non-ASCII query (`é`) matches `É`
    /// case-insensitively under regex but not under literal. Pre-existing
    /// (the literal folder is unchanged); not worth a slower literal path.
    pub fn compile(query: &str, regex: bool) -> Result<SearchQuery, regex::Error> {
        let sensitive = smart_case_sensitive(query);
        if regex {
            let re = regex::RegexBuilder::new(query)
                .case_insensitive(!sensitive)
                .build()?;
            Ok(SearchQuery::Regex(re))
        } else {
            Ok(SearchQuery::Literal {
                query: query.to_string(),
                sensitive,
            })
        }
    }

    /// Locate every non-overlapping match in `haystack`, left-to-right,
    /// as byte ranges into `haystack`. Literal queries defer to
    /// [`find_matches`]; regex queries walk `find_iter` (already
    /// non-overlapping). Zero-width regex matches (`^`, `\b`, `a*` on a
    /// non-match) are dropped — an empty span has nothing to highlight
    /// and would stall the overlay's boundary walk.
    pub fn find(&self, haystack: &str) -> Vec<Range<usize>> {
        match self {
            SearchQuery::Literal { query, sensitive } => find_matches(haystack, query, *sensitive),
            SearchQuery::Regex(re) => re
                .find_iter(haystack)
                .filter(|m| m.start() != m.end())
                .map(|m| m.start()..m.end())
                .collect(),
        }
    }

    /// True for a regex query — drives the active-search `regex` status
    /// marker (literal is the default, so it shows nothing).
    pub fn is_regex(&self) -> bool {
        matches!(self, SearchQuery::Regex(_))
    }
}

/// Paint match backgrounds onto an already-styled line.
///
/// `styled` is a line with embedded SGR escapes (syntect output, or a
/// plain copy). `ranges` are byte offsets into the line's *raw visible
/// text* — the same offsets [`find_matches`] returns — and must be
/// sorted and non-overlapping. `current` is the index *within `ranges`*
/// of the active match (the one `n`/`p` landed on), or `None` when the
/// active match is on another line.
///
/// A match gets an explicit background **and** foreground pair — the
/// syntax colour underneath is dropped so matched text looks uniform
/// regardless of what it was (an XML tag and the text inside it
/// highlight the same). Inside a span the styled line's own foreground
/// escapes are suppressed and tracked; when the span closes the syntax
/// colour is restored so the rest of the line is unaffected.
///
/// Both states' colours come from the theme's `accent` hue — the
/// current match vivid (`search_current_style`), the rest muted
/// (`search_match_style`) — each paired with a neutral contrasting
/// foreground. Returns `styled` unchanged when `ranges` is empty.
pub fn overlay_matches(
    styled: &str,
    ranges: &[Range<usize>],
    current: Option<usize>,
    theme: &PeekTheme,
) -> String {
    if ranges.is_empty() {
        return styled.to_string();
    }
    let sm = theme.style_mode;
    let (match_bg_c, match_fg_c) = theme.search_match_style();
    let (current_bg_c, current_fg_c) = theme.search_current_style();
    let match_bg = sm.bg_seq(match_bg_c);
    let match_fg = sm.fg_seq(match_fg_c);
    let current_bg = sm.bg_seq(current_bg_c);
    let current_fg = sm.fg_seq(current_fg_c);
    let bg_off = sm.reset_bg();
    let fg_off = sm.reset_fg();

    let mut out = String::with_capacity(styled.len() + ranges.len() * 32);
    let mut raw_pos = 0usize;
    let mut open: Option<usize> = None;
    let mut next = 0usize;
    // Tracks the styled line's own foreground so it can be restored when
    // a match span closes (only `.fg()` is read — the input is
    // foreground-only syntect output).
    let mut active = ActiveStyle::default();

    // Open / close match spans at every boundary the raw cursor has
    // reached. Looped because adjacent ranges close one and open the
    // next at the same `raw_pos`.
    macro_rules! sync_boundaries {
        () => {
            loop {
                if let Some(k) = open {
                    if raw_pos == ranges[k].end {
                        let bg = active.bg();
                        out.push_str(if bg.is_empty() { bg_off } else { bg });
                        let fg = active.fg();
                        out.push_str(if fg.is_empty() { fg_off } else { fg });
                        open = None;
                        next = k + 1;
                        continue;
                    }
                } else if next < ranges.len() && raw_pos == ranges[next].start {
                    let (bg, fg) = if current == Some(next) {
                        (&current_bg, &current_fg)
                    } else {
                        (&match_bg, &match_fg)
                    };
                    out.push_str(bg);
                    out.push_str(fg);
                    open = Some(next);
                    continue;
                }
                break;
            }
        };
    }

    for token in scan(styled) {
        match token {
            Sgr::Esc(esc) => {
                // Track the syntax foreground for post-span restore.
                // Inside a span the styled line's own colours are
                // suppressed so the match style stays uniform; outside,
                // copy through.
                active.observe(esc);
                if let Some(k) = open {
                    match peek_theme::classify(esc) {
                        peek_theme::SgrKind::ResetAll => {
                            out.push_str(esc);
                            let (bg, fg) = if current == Some(k) {
                                (&current_bg, &current_fg)
                            } else {
                                (&match_bg, &match_fg)
                            };
                            out.push_str(bg);
                            out.push_str(fg);
                        }
                        peek_theme::SgrKind::Other => out.push_str(esc),
                        _ => {}
                    }
                } else {
                    out.push_str(esc);
                }
            }
            Sgr::Text(text) => {
                for ch in text.chars() {
                    sync_boundaries!();
                    out.push(ch);
                    raw_pos += ch.len_utf8();
                }
            }
        }
    }
    // Flush a span that runs to end-of-line.
    sync_boundaries!();
    out
}

/// One search match: a byte range within the visible text of logical
/// line `line`.
struct MatchPos {
    line: usize,
    range: Range<usize>,
}

/// Why a scan stopped before the source ran out. Carried by
/// [`SearchState`] (and the table view's cell search) so the truncation
/// warning can name the actual cause — a match-cap stop must not claim
/// a byte budget that was never applied.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum ScanStop {
    /// Cumulative scanned bytes reached the budget
    /// ([`SEARCH_SCAN_MAX_BYTES`] for the streaming callers).
    ByteBudget,
    /// The match list reached [`MAX_MATCHES`].
    MatchCap,
    /// The source errored mid-walk (table record walk only).
    Error,
}

/// The result of a search scan: every match (flat, ordered by
/// `(line, range.start)`) plus the index `n`/`p` cycle through. Shared
/// by every searchable mode — each scans its own lines into one of
/// these, then leans on the methods here to render and navigate.
pub struct SearchState {
    matches: Vec<MatchPos>,
    current: usize,
    /// `Some` when the scan stopped before the source ran out, with the
    /// cause. Matches (and the total) past the stop point are unknown;
    /// the status segment marks the counts as partial.
    stop: Option<ScanStop>,
    /// The query was a regex — drives the `regex` status marker.
    is_regex: bool,
}

impl SearchState {
    /// Scan the visible text of `lines` for `query`. Each line's SGR
    /// escapes are stripped before matching, so the returned ranges are
    /// byte offsets into visible text — exactly what [`overlay_matches`]
    /// expects. The scan stops at [`MAX_MATCHES`]. `lines` is anything
    /// string-like (`&str`, `String`, `&String`) so streamed and cached
    /// sources both fit.
    pub fn scan<S: AsRef<str>>(lines: impl Iterator<Item = S>, query: &SearchQuery) -> SearchState {
        Self::scan_capped(lines, query, u64::MAX)
    }

    /// [`scan`](Self::scan) with a byte budget for streaming sources:
    /// stop (and mark the state truncated) once the cumulative visible
    /// length of consumed lines reaches `max_bytes`. Callers over
    /// unbounded data pass [`SEARCH_SCAN_MAX_BYTES`]; in-memory callers
    /// use plain `scan`.
    pub fn scan_capped<S: AsRef<str>>(
        lines: impl Iterator<Item = S>,
        query: &SearchQuery,
        max_bytes: u64,
    ) -> SearchState {
        Self::scan_weighted(
            lines.map(|line| {
                let cost = line.as_ref().len() as u64 + 1;
                (line, cost)
            }),
            query,
            max_bytes,
        )
    }

    /// Charge source bytes even when decoding removes formatting controls.
    pub(crate) fn scan_weighted<S: AsRef<str>>(
        lines: impl Iterator<Item = (S, u64)>,
        query: &SearchQuery,
        max_bytes: u64,
    ) -> SearchState {
        let mut matches = Vec::new();
        let mut stop = None;
        let mut scanned: u64 = 0;
        'scan: for (idx, (line, cost)) in lines.enumerate() {
            if scanned >= max_bytes {
                stop = Some(ScanStop::ByteBudget);
                break;
            }
            let line = line.as_ref();
            scanned = scanned.saturating_add(cost);
            let visible = peek_theme::strip_ansi(line);
            for range in query.find(&visible) {
                matches.push(MatchPos { line: idx, range });
                if matches.len() >= MAX_MATCHES {
                    stop = Some(ScanStop::MatchCap);
                    break 'scan;
                }
            }
        }
        SearchState {
            matches,
            current: 0,
            stop,
            is_regex: query.is_regex(),
        }
    }

    /// True when the scan stopped early (match cap or byte budget) —
    /// the match list and total are lower bounds, not the full file.
    pub fn truncated(&self) -> bool {
        self.stop.is_some()
    }

    /// Why the scan stopped early, `None` when it covered the source.
    pub fn stop(&self) -> Option<ScanStop> {
        self.stop
    }

    /// Total match count.
    #[cfg(any(test, feature = "testing"))]
    pub fn match_count(&self) -> usize {
        self.matches.len()
    }

    /// Line of the first match, or `None` when the query found nothing.
    pub fn first_line(&self) -> Option<usize> {
        self.matches.first().map(|m| m.line)
    }

    /// Move the `n`/`p` cursor by `delta` (wrapping at both ends) and
    /// return the new current match's line. `None` when there are no
    /// matches.
    pub fn step(&mut self, delta: isize) -> Option<usize> {
        let n = self.matches.len();
        if n == 0 {
            return None;
        }
        self.current = (self.current as isize + delta).rem_euclid(n as isize) as usize;
        Some(self.matches[self.current].line)
    }

    /// Match ranges on logical line `line`, plus the local index (into
    /// the returned `Vec`) of the current match when it falls on this
    /// line. `None` when the line has no matches.
    pub fn line_overlay(&self, line: usize) -> Option<(Vec<Range<usize>>, Option<usize>)> {
        let lo = self.matches.partition_point(|m| m.line < line);
        let hi = self.matches.partition_point(|m| m.line <= line);
        if lo == hi {
            return None;
        }
        let ranges = self.matches[lo..hi]
            .iter()
            .map(|m| m.range.clone())
            .collect();
        // `.then` (lazy) not `.then_some` — `current - lo` underflows
        // for any line rendered after the current match's line.
        let current = (lo..hi).contains(&self.current).then(|| self.current - lo);
        Some((ranges, current))
    }

    /// Status-line segment for the active search: `cur/total` in the
    /// muted colour, or `no match` in the warning colour. A truncated
    /// scan marks the total as a lower bound (`12/3400+`, `no match
    /// (partial scan)`) so the counts never claim full-file coverage
    /// they don't have.
    pub fn status_segment(&self, theme: &PeekTheme) -> (String, Color) {
        let color = if self.matches.is_empty() {
            theme.warning
        } else {
            theme.muted
        };
        (
            search_status_label(
                self.current,
                self.matches.len(),
                self.truncated(),
                self.is_regex,
            ),
            color,
        )
    }
}

/// [`count_status_label`] with the active-search `regex` marker prepended
/// when the query was a regex. Literal search is the default and shows
/// nothing extra — the status bar carries only non-default state. Shared
/// by [`SearchState`] and the table view's cell search so both render the
/// marker identically.
pub fn search_status_label(
    current: usize,
    total: usize,
    truncated: bool,
    is_regex: bool,
) -> String {
    let label = count_status_label(current, total, truncated);
    if is_regex {
        format!("regex {label}")
    } else {
        label
    }
}

/// Status-label text for a search count: `cur/total` (`+` suffix marks
/// the total as a lower bound after a truncated scan) or `no match`
/// (`no match (partial scan)` when truncated). The one home for the
/// partial-scan wording — [`SearchState`] and the table view's cell
/// search render different match structs but must agree on this label,
/// or the status bar contradicts itself across views.
pub fn count_status_label(current: usize, total: usize, truncated: bool) -> String {
    if total == 0 {
        let label = if truncated {
            "no match (partial scan)"
        } else {
            "no match"
        };
        label.to_string()
    } else {
        let plus = if truncated { "+" } else { "" };
        format!("{}/{}{plus}", current + 1, total)
    }
}

/// Warning text pushed when a scan stops early, worded by cause — a
/// match-cap or error stop must not claim the 256 MB byte budget.
/// `scanned` names what the byte budget covered — `""` for plain file
/// text, `" of cell text"` for the table walk — keeping the two sites'
/// wording in lockstep with the budget constant.
pub fn truncated_scan_warning(stop: ScanStop, scanned: &str) -> String {
    match stop {
        ScanStop::ByteBudget => format!(
            "search covers only the first {} MB{scanned}",
            SEARCH_SCAN_MAX_BYTES / (1024 * 1024)
        ),
        ScanStop::MatchCap => format!(
            "search stopped after {} matches; counts are partial",
            MAX_MATCHES
        ),
        ScanStop::Error => "search stopped early on a read error; counts are partial".to_string(),
    }
}

/// Paint search-match backgrounds onto a freshly-sliced viewport. `win`
/// is the visible lines, `scroll` their offset into the full line list
/// (so logical line indices line up with the scan). No-op when no
/// search is active.
pub fn overlay_window(
    win: &mut [String],
    scroll: usize,
    search: Option<&SearchState>,
    theme: &PeekTheme,
) {
    let Some(search) = search else {
        return;
    };
    for (offset, line) in win.iter_mut().enumerate() {
        if let Some((ranges, current)) = search.line_overlay(scroll + offset) {
            *line = overlay_matches(line, &ranges, current, theme);
        }
    }
}

/// Minimal horizontal-scroll offset to bring the visible-column span
/// `[start, end)` into a `cols`-wide viewport currently scrolled to
/// `h_scroll`. Returns `h_scroll` unchanged when the span already sits
/// fully on screen — a match jump pans only when, and only as far as,
/// needed, never disturbing an already-visible hit. A span wider than
/// the viewport anchors its start.
///
/// The shared rule for any view pairing search with character-offset
/// horizontal scroll (`ObjectTableMode`, wrap-off `ContentMode`).
pub fn reveal_h_scroll(h_scroll: usize, cols: usize, start: usize, end: usize) -> usize {
    if cols == 0 {
        return h_scroll; // no viewport geometry recorded yet
    }
    let wider_than_viewport = end.saturating_sub(start) >= cols;
    if wider_than_viewport || start < h_scroll {
        // Off the left edge, or a match too wide to ever fit — anchor
        // the start at the left.
        start
    } else if end > h_scroll + cols {
        // Off the right edge — pan right just enough.
        end - cols
    } else {
        h_scroll // already fully visible
    }
}

#[cfg(test)]
mod tests {
    use peek_theme::{PeekThemeName, StyleMode, make_peek_theme};

    use super::*;

    /// Compile a literal query for the scan tests (the default engine).
    fn lit(q: &str) -> SearchQuery {
        SearchQuery::compile(q, false).unwrap()
    }

    /// Compile a regex query.
    fn rx(q: &str) -> SearchQuery {
        SearchQuery::compile(q, true).unwrap()
    }

    #[test]
    fn reveal_h_scroll_pans_only_when_needed() {
        // Already fully visible — no move.
        assert_eq!(reveal_h_scroll(0, 80, 10, 15), 0);
        assert_eq!(reveal_h_scroll(20, 80, 30, 40), 20);
        // Off the right edge — end lands at the right edge.
        assert_eq!(reveal_h_scroll(0, 80, 100, 105), 25);
        // Off the left edge — start lands at the left edge.
        assert_eq!(reveal_h_scroll(50, 80, 10, 15), 10);
        // Match wider than the viewport — anchor its start.
        assert_eq!(reveal_h_scroll(0, 20, 5, 40), 5);
        // No geometry — unchanged.
        assert_eq!(reveal_h_scroll(7, 0, 10, 15), 7);
    }

    #[test]
    fn scan_capped_stops_at_byte_budget_and_marks_truncated() {
        // 10-byte lines (incl. the counted newline); budget admits ~3.
        let lines = (0..100).map(|i| format!("hit {i:04}"));
        let s = SearchState::scan_capped(lines, &lit("hit"), 30);
        assert_eq!(s.stop(), Some(ScanStop::ByteBudget));
        let n = s.match_count();
        assert!(
            (1..100).contains(&n),
            "should find some but not all matches, got {n}"
        );

        // Same data, unbounded budget: complete and not truncated.
        let lines = (0..100).map(|i| format!("hit {i:04}"));
        let s = SearchState::scan_capped(lines, &lit("hit"), u64::MAX);
        assert!(!s.truncated());
        assert_eq!(s.match_count(), 100);
    }

    #[test]
    fn scan_marks_truncated_at_match_cap() {
        let s = SearchState::scan((0..MAX_MATCHES + 10).map(|_| "x"), &lit("x"));
        assert_eq!(s.stop(), Some(ScanStop::MatchCap));
        assert_eq!(s.match_count(), MAX_MATCHES);
    }

    /// Each stop cause must produce a warning that names what actually
    /// happened — a match-cap stop claiming the 256 MB byte budget was
    /// the original bug.
    #[test]
    fn truncated_scan_warning_words_each_cause() {
        assert!(truncated_scan_warning(ScanStop::ByteBudget, "").contains("256 MB"));
        let cap = truncated_scan_warning(ScanStop::MatchCap, "");
        assert!(cap.contains("matches") && !cap.contains("MB"));
        let err = truncated_scan_warning(ScanStop::Error, "");
        assert!(err.contains("error") && !err.contains("MB"));
    }

    #[test]
    fn status_segment_marks_partial_counts() {
        let theme = make_peek_theme(PeekThemeName::IdeaDark, StyleMode::TrueColor);

        let full = SearchState::scan(["hit", "hit"].iter(), &lit("hit"));
        assert_eq!(full.status_segment(&theme).0, "1/2");

        let capped = SearchState::scan_capped((0..50).map(|_| "hit"), &lit("hit"), 10);
        assert!(capped.truncated());
        assert!(capped.status_segment(&theme).0.ends_with('+'));

        let no_hit = SearchState::scan_capped((0..50).map(|_| "miss"), &lit("zzz"), 10);
        assert_eq!(no_hit.status_segment(&theme).0, "no match (partial scan)");
    }

    #[test]
    fn smart_case_detects_uppercase() {
        assert!(!smart_case_sensitive("foo"));
        assert!(!smart_case_sensitive("foo_bar 123"));
        assert!(smart_case_sensitive("Foo"));
        assert!(smart_case_sensitive("fooBAR"));
    }

    #[test]
    fn search_query_literal_matches_substring() {
        // '.' is a plain character in a literal query.
        assert_eq!(lit("a.b").find("a.b axb"), vec![0..3]);
    }

    #[test]
    fn search_query_regex_matches_pattern() {
        // '.' is any-char in a regex — both forms match.
        assert_eq!(rx("a.b").find("a.b axb"), vec![0..3, 4..7]);
    }

    #[test]
    fn search_query_regex_drops_zero_width() {
        // `a*` matches empty at every position; zero-width spans are
        // dropped, leaving only the real run.
        assert_eq!(rx("a*").find("baaab"), vec![1..4]);
    }

    #[test]
    fn search_query_regex_smart_case() {
        // All-lowercase pattern → case-insensitive.
        assert_eq!(rx("foo").find("FOO foo").len(), 2);
        // An uppercase character → case-sensitive.
        assert_eq!(rx("Foo").find("FOO Foo foo"), vec![4..7]);
    }

    #[test]
    fn search_query_bad_regex_errors_but_literal_ok() {
        assert!(SearchQuery::compile("a(b", true).is_err());
        // The same string is a fine literal.
        assert!(SearchQuery::compile("a(b", false).is_ok());
    }

    #[test]
    fn status_segment_marks_regex_query() {
        let theme = make_peek_theme(PeekThemeName::IdeaDark, StyleMode::TrueColor);
        let s = SearchState::scan(["a hit"].iter(), &rx("h.t"));
        assert_eq!(s.status_segment(&theme).0, "regex 1/1");
    }

    #[test]
    fn find_matches_case_sensitive() {
        assert_eq!(find_matches("foo Foo foo", "foo", true), vec![0..3, 8..11]);
        assert_eq!(find_matches("foo Foo foo", "Foo", true), vec![4..7]);
        assert_eq!(find_matches("abc", "xyz", true), Vec::<Range<usize>>::new());
    }

    #[test]
    fn find_matches_case_insensitive() {
        assert_eq!(
            find_matches("foo Foo FOO", "foo", false),
            vec![0..3, 4..7, 8..11]
        );
    }

    #[test]
    fn find_matches_non_overlapping() {
        // "aaaa" with query "aa" → two matches, not three.
        assert_eq!(find_matches("aaaa", "aa", true), vec![0..2, 2..4]);
    }

    #[test]
    fn find_matches_non_ascii_offsets_exact() {
        // "äbäb" — each 'ä' is 2 bytes: ä@0 b@2 ä@3 b@5.
        let h = "äbäb";
        assert_eq!(find_matches(h, "b", false), vec![2..3, 5..6]);
        // Case-insensitive match that includes the non-ASCII char keeps
        // exact byte length.
        assert_eq!(find_matches("xÄy", "ä", false), Vec::<Range<usize>>::new());
        assert_eq!(find_matches("xäy", "ä", false), vec![1..3]);
    }

    #[test]
    fn find_matches_empty_query() {
        assert_eq!(find_matches("abc", "", true), Vec::<Range<usize>>::new());
    }

    #[test]
    fn overlay_empty_ranges_passthrough() {
        let theme = make_peek_theme(PeekThemeName::IdeaDark, StyleMode::TrueColor);
        assert_eq!(overlay_matches("hello", &[], None, &theme), "hello");
    }

    /// Sequences for the non-current and current match styles, plus the
    /// shared resets — keeps the overlay assertions readable.
    fn match_seqs(theme: &PeekTheme) -> (String, String, String, String, String, String) {
        let sm = theme.style_mode;
        let (mbg, mfg) = theme.search_match_style();
        let (cbg, cfg) = theme.search_current_style();
        (
            sm.bg_seq(mbg),
            sm.fg_seq(mfg),
            sm.bg_seq(cbg),
            sm.fg_seq(cfg),
            sm.reset_bg().to_string(),
            sm.reset_fg().to_string(),
        )
    }

    #[test]
    fn overlay_plain_line_wraps_match() {
        let theme = make_peek_theme(PeekThemeName::IdeaDark, StyleMode::TrueColor);
        let (mbg, mfg, _, _, bg_off, fg_off) = match_seqs(&theme);
        // "abcde" with match 1..3 → a {mbg}{mfg} bc {bg_off}{fg_off} de.
        // No prior syntax colour, so the span closes back to default fg.
        assert_eq!(
            overlay_matches("abcde", std::slice::from_ref(&(1..3)), None, &theme),
            format!("a{mbg}{mfg}bc{bg_off}{fg_off}de")
        );
    }

    #[test]
    fn overlay_current_uses_distinct_style() {
        let theme = make_peek_theme(PeekThemeName::IdeaDark, StyleMode::TrueColor);
        let (mbg, mfg, cbg, cfg, bg_off, fg_off) = match_seqs(&theme);
        // The current match's background must differ from the rest.
        assert_ne!(mbg, cbg);
        // Two matches; index 1 is current — it gets the vivid style.
        assert_eq!(
            overlay_matches("x1x2x", &[1..2, 3..4], Some(1), &theme),
            format!("x{mbg}{mfg}1{bg_off}{fg_off}x{cbg}{cfg}2{bg_off}{fg_off}x")
        );
    }

    #[test]
    fn overlay_skips_escape_sequences_for_raw_offset() {
        let theme = make_peek_theme(PeekThemeName::IdeaDark, StyleMode::TrueColor);
        let (mbg, mfg, _, _, bg_off, fg_off) = match_seqs(&theme);
        // Styled "ab" where 'a' carries a fg escape; raw text is "ab",
        // match 1..2 must land on 'b' regardless of the escape bytes.
        let fg = theme.style_mode.fg_seq(theme.foreground);
        let styled = format!("{fg}ab\x1b[0m");
        let got = overlay_matches(&styled, std::slice::from_ref(&(1..2)), None, &theme);
        // A reset inside a match updates attributes, then restores the
        // search colors until the match ends.
        assert_eq!(
            got,
            format!("{fg}a{mbg}{mfg}b\x1b[0m{mbg}{mfg}{bg_off}{fg_off}")
        );
    }

    #[test]
    fn overlay_restores_syntax_color_after_match() {
        let theme = make_peek_theme(PeekThemeName::IdeaDark, StyleMode::TrueColor);
        let (mbg, mfg, _, _, bg_off, _) = match_seqs(&theme);
        // A syntax fg ("red") is active across the match; after the span
        // closes, the syntax colour must resume — not a bare reset.
        let red = "\x1b[31m";
        let styled = format!("{red}abcd\x1b[0m");
        let got = overlay_matches(&styled, std::slice::from_ref(&(1..2)), None, &theme);
        assert_eq!(got, format!("{red}a{mbg}{mfg}b{bg_off}{red}cd\x1b[0m"));
    }

    #[test]
    fn overlay_match_to_end_of_line() {
        let theme = make_peek_theme(PeekThemeName::IdeaDark, StyleMode::TrueColor);
        let (mbg, mfg, _, _, bg_off, fg_off) = match_seqs(&theme);
        assert_eq!(
            overlay_matches("abc", std::slice::from_ref(&(1..3)), None, &theme),
            format!("a{mbg}{mfg}bc{bg_off}{fg_off}")
        );
    }

    #[test]
    fn search_state_scan_finds_and_steps() {
        let lines = ["alpha", "beta hit", "hit again", "delta"];
        let mut s = SearchState::scan(lines.iter(), &lit("hit"));
        assert_eq!(s.match_count(), 2);
        assert_eq!(s.first_line(), Some(1));
        // step forward, wrap, step back.
        assert_eq!(s.step(1), Some(2));
        assert_eq!(s.step(1), Some(1));
        assert_eq!(s.step(-1), Some(2));
    }

    #[test]
    fn search_state_strips_ansi_before_matching() {
        // A styled line: the escape bytes must not shift the match
        // offset, and must not themselves be searchable.
        let styled = "\x1b[31mfn\x1b[0m main";
        let s = SearchState::scan(std::iter::once(styled), &lit("main"));
        let (ranges, _) = s.line_overlay(0).expect("match on line 0");
        // "fn main" — "main" starts at visible byte 3.
        assert_eq!(ranges, vec![3..7]);
    }

    #[test]
    fn search_state_line_overlay_marks_current() {
        let lines = ["x x", "x"];
        let mut s = SearchState::scan(lines.iter(), &lit("x"));
        // matches: line0@0, line0@2, line1@0. current = 0.
        let (ranges, current) = s.line_overlay(0).unwrap();
        assert_eq!(ranges, vec![0..1, 2..3]);
        assert_eq!(current, Some(0));
        // Advance to the third match (line 1); line 0 no longer current.
        s.step(1);
        s.step(1);
        assert_eq!(s.line_overlay(0).unwrap().1, None);
        assert_eq!(s.line_overlay(1).unwrap().1, Some(0));
    }

    #[test]
    fn search_state_status_segment() {
        let theme = make_peek_theme(PeekThemeName::IdeaDark, StyleMode::TrueColor);
        let hit = SearchState::scan(["a hit"].iter(), &lit("hit"));
        assert_eq!(hit.status_segment(&theme).0, "1/1");
        let miss = SearchState::scan(["abc"].iter(), &lit("zzz"));
        assert_eq!(miss.status_segment(&theme).0, "no match");
    }

    #[test]
    fn overlay_window_paints_only_matched_lines() {
        let theme = make_peek_theme(PeekThemeName::IdeaDark, StyleMode::TrueColor);
        let s = SearchState::scan(["nope", "yes hit", "nope"].iter(), &lit("hit"));
        let mut win = vec!["yes hit".to_string(), "nope".to_string()];
        // Window starts at scroll 1 → win[0] is line 1 (has a match).
        overlay_window(&mut win, 1, Some(&s), &theme);
        assert!(win[0].contains("hit") && win[0].len() > "yes hit".len());
        assert_eq!(win[1], "nope");
    }
}
