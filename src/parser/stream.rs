//! Streaming building blocks shared by the RDF readers.
//!
//! * [`CharSource`] decodes UTF-8 from any [`BufRead`] one character at a
//!   time, keeping only the reader's own buffer (its *window*) plus a few
//!   characters of lookahead in memory — never the whole document. (A reader
//!   that recognises a whole statement in the window can take it undecoded.) A
//!   multi-byte character split across two buffer refills is reassembled; an
//!   invalid byte sequence decodes to U+FFFD and is reported through
//!   [`CharSource::take_bad_utf8`] so a reader can fail (strict) or skip
//!   (tolerant) the statement it occurred in.
//! * [`StatementSink`] receives a reader's output one *statement* at a time
//!   (the quads one `s p o .` / `s p o g .` / Turtle statement produced), and
//!   decides what a syntax error means: a strict sink returns the error (the
//!   parse stops), a tolerant one records it and returns `Ok` (the reader
//!   resynchronises and goes on, like upstream gStore's `RDFParser`).
//! * [`BlankLabeler`] names blank nodes. Parsers call it for every labelled
//!   `_:x` and every anonymous `[]` / `( … )` node they mint. In *keep* mode
//!   (the plain `parse_*` APIs) explicit labels stay as written and minted
//!   ones are `genid-<n>`; in *scoped* mode (every bulk load) both are
//!   prefixed with a scope unique to that one document, so blank nodes of two
//!   files, or of two `gadd` / `batchInsert` calls, can never merge. Every
//!   label it produces is a valid blank-node label
//!   ([`is_valid_blank_label`](crate::model::term::is_valid_blank_label):
//!   letters, digits, `_`, `-` and inner `.`) — an explicit label outside
//!   that set is made one by
//!   [`safe_blank_label`](crate::model::term::safe_blank_label), the N-Triples
//!   / N-Quads readers pass on only labels they validated, and minted labels
//!   and scopes use only `[A-Za-z0-9_-]` — so it round-trips through
//!   [`ntriples::parse_term`](crate::parser::ntriples::parse_term) and every
//!   exporter.

use std::collections::VecDeque;
use std::io::{self, BufRead};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use crate::error::{GStoreError, Result};
use crate::model::Term;
use crate::parser::nquads::Quad;

/// Characters of lookahead a reader may ask for ([`CharSource::peek_at`]
/// offsets `0..MAX_LOOKAHEAD`). The Turtle/TriG reader peeks past a keyword
/// (`PREFIX`, `GRAPH`: 6 characters) and past a run of dots inside a
/// blank-node label or prefix name, up to `MAX_LOOKAHEAD - 1` dots and the
/// character after them (a longer run of dots ends the name).
pub const MAX_LOOKAHEAD: usize = 8;

/// The read window the bulk loaders use: the capacity of the `BufReader`
/// wrapped around a file, i.e. how much undecoded input is held at once.
pub const DEFAULT_WINDOW: usize = 64 * 1024;

/// How much input a [recording](CharSource::record_from) may hold: the bytes
/// a Turtle short string literal may run on after its first raw line break
/// (and the rest of its statement after it), so that a failed statement can
/// be [replayed](CharSource::replay) from that line break.
pub const MAX_LITERAL_SPAN: usize = 256 * 1024;

/// The built-in default of the longest single token the streaming readers
/// hold (see [`default_max_token_bytes`]): 64 MiB.
pub const DEFAULT_MAX_TOKEN_BYTES: usize = 64 << 20;

/// The process default of [`StatementSink::max_token_bytes`].
static MAX_TOKEN_BYTES: AtomicUsize = AtomicUsize::new(DEFAULT_MAX_TOKEN_BYTES);

/// The most bytes one token may take in the streaming readers (N-Triples,
/// N-Quads, Turtle, TriG): a literal's value, an IRI, a prefixed or
/// blank-node name, a number, a language tag — and a whole N-Triples /
/// N-Quads line. A longer one fails its statement (a tolerant import skips
/// and logs it), after the readers held at most this much of it (review
/// parser#5: an unterminated `"""` string, a newline-free string or IRI,
/// or one long N-Quads line was buffered whole, the line six times over).
/// [`DEFAULT_MAX_TOKEN_BYTES`] unless
/// [`set_default_max_token_bytes`] changed it (`gserver` and `gbuild` set
/// `[upload] rdf_max_token_size`); `usize::MAX` means no limit.
pub fn default_max_token_bytes() -> usize {
    MAX_TOKEN_BYTES.load(Ordering::Relaxed)
}

/// Set [`default_max_token_bytes`] for this process (`0` = no limit). It
/// applies to the parses that start afterwards, through
/// [`ImportOptions`](crate::parser::import::ImportOptions) created
/// afterwards and the plain `parse_*` functions.
pub fn set_default_max_token_bytes(bytes: usize) {
    let bytes = if bytes == 0 { usize::MAX } else { bytes };
    MAX_TOKEN_BYTES.store(bytes, Ordering::Relaxed);
}

/// The error of a token longer than `max` bytes ([`default_max_token_bytes`]).
pub fn token_too_long(line: usize, what: &str, max: usize) -> GStoreError {
    GStoreError::RdfParse {
        line,
        msg: format!(
            "{what} is longer than {max} bytes, the limit of one token \
             ([upload] rdf_max_token_size)"
        ),
    }
}

/// Marks a lookahead entry decoded from an invalid UTF-8 sequence (the low
/// bits hold its byte length).
const BAD: u8 = 0x80;
/// The byte-length bits of a lookahead entry.
const LEN: u8 = 0x7F;

/// What a [`CharSource`] recorded for a replay (see
/// [`record_from`](CharSource::record_from)).
#[derive(Debug)]
struct Recording {
    /// The characters consumed since the recording started, with their
    /// lookahead entries' length bits.
    chars: Vec<(char, u8)>,
    /// Their encoded size.
    bytes: usize,
    /// The line the recording started on.
    line: usize,
    /// Inside the literal that started it: running past
    /// [`MAX_LITERAL_SPAN`] then ends the input (see
    /// [`CharSource::replay`]); past it, the recording is dropped.
    in_literal: bool,
    /// The literal ran past [`MAX_LITERAL_SPAN`].
    overflow: bool,
}

/// A bounded-memory UTF-8 character stream over a [`BufRead`].
///
/// Memory held: the reader's own buffer (the window), at most
/// [`MAX_LOOKAHEAD`] decoded characters and a 4-byte carry for a character
/// split across refills — and, while a reader [records](Self::record_from)
/// for a replay, at most [`MAX_LITERAL_SPAN`] bytes of input. Nothing else
/// of the input is retained.
pub struct CharSource<R> {
    inner: R,
    /// Decoded lookahead: `(char, encoded byte length | BAD)`; after a
    /// [`replay`](Self::replay) it may hold more than [`MAX_LOOKAHEAD`].
    look: VecDeque<(char, u8)>,
    /// 1-based line of the next character [`bump`](Self::bump) returns.
    line: usize,
    eof: bool,
    io_error: Option<io::Error>,
    /// A character decoded from invalid UTF-8 was consumed (see
    /// [`take_bad_utf8`](Self::take_bad_utf8)).
    bad_utf8: bool,
    /// Bytes of the characters consumed so far.
    consumed: u64,
    /// The input consumed since [`record_from`](Self::record_from).
    record: Option<Recording>,
}

impl<R: BufRead> CharSource<R> {
    pub fn new(inner: R) -> CharSource<R> {
        CharSource {
            inner,
            look: VecDeque::with_capacity(MAX_LOOKAHEAD),
            line: 1,
            eof: false,
            io_error: None,
            bad_utf8: false,
            consumed: 0,
            record: None,
        }
    }

    /// The line (1-based) of the next character.
    pub fn line(&self) -> usize {
        self.line
    }

    /// Bytes of input consumed so far (characters returned by `bump`).
    pub fn consumed_bytes(&self) -> u64 {
        self.consumed
    }

    /// Characters currently decoded ahead of the cursor (never more than
    /// [`MAX_LOOKAHEAD`]).
    pub fn lookahead_len(&self) -> usize {
        self.look.len()
    }

    /// The I/O error that ended the input early, if any (taken once).
    pub fn take_io_error(&mut self) -> Option<io::Error> {
        self.io_error.take()
    }

    /// Whether a character decoded from an invalid UTF-8 sequence (as
    /// U+FFFD) was consumed ([`bump`](Self::bump)) since the last call;
    /// resets the flag. Only consumed characters count, so a bad byte the
    /// reader has merely looked ahead at is charged to the statement that
    /// reads it, not to the one being finished (review parser#12).
    pub fn take_bad_utf8(&mut self) -> bool {
        std::mem::take(&mut self.bad_utf8)
    }

    /// Set the flag [`take_bad_utf8`](Self::take_bad_utf8) reports (to put
    /// back one taken while a part of the input, a comment, was checked on
    /// its own).
    pub fn flag_bad_utf8(&mut self) {
        self.bad_utf8 = true;
    }

    /// Show `f` the input that is read but not decoded yet (never empty),
    /// reading more when there is none; `None` at the end of the input. This
    /// is the only place that reads: whoever finds the end of the input or an
    /// I/O error here leaves it recorded for everyone (`eof`, and
    /// [`take_io_error`](Self::take_io_error)), so a reader that fails once
    /// and then reports its end can never pass for a complete document.
    fn with_input<T>(&mut self, f: impl FnOnce(&[u8]) -> T) -> Option<T> {
        if self.eof {
            return None;
        }
        let buf = loop {
            match self.inner.fill_buf() {
                Ok(b) => break b,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => {
                    self.io_error = Some(e);
                    self.eof = true;
                    return None;
                }
            }
        };
        if buf.is_empty() {
            self.eof = true;
            return None;
        }
        Some(f(buf))
    }

    /// Decode one more character into the lookahead. `false` at the end of
    /// the input (or after an I/O error, kept for
    /// [`take_io_error`](Self::take_io_error)).
    fn decode_one(&mut self) -> bool {
        let Some(b0) = self.with_input(|buf| buf[0]) else {
            return false;
        };
        if b0 < 0x80 {
            self.inner.consume(1);
            self.look.push_back((b0 as char, 1));
        } else {
            self.decode_multibyte(b0);
        }
        true
    }

    /// [`decode_one`](Self::decode_one) for a character that starts with `b0`,
    /// not an ASCII one. (Apart, so that decoding ASCII stays small enough to
    /// be inlined where characters are read.)
    fn decode_multibyte(&mut self, b0: u8) {
        let n = utf8_len(b0);
        // The character the first `n` bytes make (`None` when they make none,
        // or when `b0` starts nothing), if the buffer holds them.
        let decoded = self
            .with_input(|buf| {
                let seq = std::str::from_utf8(buf.get(..n)?);
                Some(seq.ok().and_then(|s| s.chars().next()))
            })
            .flatten();
        if let Some(c) = decoded {
            let (c, len, taken) = match c {
                Some(c) => (c, n as u8, n),
                None => ('\u{FFFD}', 1 | BAD, 1),
            };
            self.inner.consume(taken);
            self.look.push_back((c, len));
            return;
        }
        // The character straddles the end of the buffer: gather it, one
        // continuation byte at a time. A byte that is not one (an invalid
        // lead byte followed by ASCII, say) is left for the next character,
        // as the path above leaves it — so what is decoded never depends on
        // where the read window happens to end.
        let mut tmp = [0u8; 4];
        tmp[0] = b0;
        self.inner.consume(1);
        let mut have = 1usize;
        while have < n {
            match self.with_input(|buf| buf[0]) {
                Some(b) if b & 0xC0 == 0x80 => {
                    tmp[have] = b;
                    have += 1;
                    self.inner.consume(1);
                }
                _ => break,
            }
        }
        match std::str::from_utf8(&tmp[..have])
            .ok()
            .filter(|_| have == n)
            .and_then(|s| s.chars().next())
        {
            Some(c) => self.look.push_back((c, n as u8)),
            None => {
                self.look.push_back(('\u{FFFD}', have.max(1) as u8 | BAD));
            }
        }
    }

    /// Consume one unit of the input (a statement) without decoding it
    /// character by character, if `scan` recognises it: past blanks, tabs
    /// and line breaks, `scan` gets the undecoded input, takes from it what
    /// it recognises and answers how many bytes that was. When it answers
    /// `None`, only that white space is consumed — exactly as
    /// [`bump`](Self::bump) would — and the caller goes on reading characters
    /// at the same place.
    ///
    /// `scan` sees what the reader's buffer happens to hold, so it must
    /// refuse a unit whose end (or whatever tells that it ended) is not in
    /// it. What it accepts must be valid UTF-8 without a line break: the line
    /// count is not looked at again. `scan` is not called when something
    /// other than such white space was already decoded, while a
    /// [recording](Self::record_from) runs, and at the end of the input.
    /// Whether a unit was taken.
    pub(crate) fn take_undecoded(&mut self, scan: impl FnOnce(&[u8]) -> Option<usize>) -> bool {
        if self.record.is_some() {
            return false;
        }
        while let Some(&(c, _)) = self.look.front() {
            if !matches!(c, ' ' | '\t' | '\r' | '\n') {
                return false;
            }
            self.bump();
        }
        let mut scan = Some(scan);
        loop {
            let read = self.with_input(|buf| {
                let mut lines = 0;
                let mut blanks = 0;
                for &b in buf {
                    match b {
                        b' ' | b'\t' | b'\r' => {}
                        b'\n' => lines += 1,
                        _ => break,
                    }
                    blanks += 1;
                }
                let rest = &buf[blanks..];
                // `None`: only white space, look at the next buffer.
                let taken = if rest.is_empty() {
                    None
                } else {
                    scan.take().map(|scan| scan(rest))
                };
                (blanks, lines, taken)
            });
            let Some((blanks, lines, taken)) = read else {
                return false;
            };
            let n = blanks + taken.flatten().unwrap_or(0);
            self.inner.consume(n);
            self.consumed += n as u64;
            self.line += lines;
            if let Some(taken) = taken {
                return taken.is_some();
            }
        }
    }

    /// The character `k` positions ahead (`0` = the next one).
    pub fn peek_at(&mut self, k: usize) -> Option<char> {
        debug_assert!(k < MAX_LOOKAHEAD);
        if self.record.as_ref().is_some_and(|r| r.overflow) {
            return None;
        }
        while self.look.len() <= k {
            if !self.decode_one() {
                return None;
            }
        }
        self.look.get(k).map(|&(c, _)| c)
    }

    /// The next character.
    pub fn peek(&mut self) -> Option<char> {
        self.peek_at(0)
    }

    /// Consume and return the next character.
    pub fn bump(&mut self) -> Option<char> {
        if self.look.is_empty() && !self.decode_one() {
            return None;
        }
        if let Some(r) = &mut self.record {
            let n = usize::from(self.look.front()?.1 & LEN);
            if r.overflow {
                return None;
            }
            if r.bytes + n > MAX_LITERAL_SPAN {
                if r.in_literal {
                    // The literal ran too far: the input "ends" here until
                    // the reader replays (its parse fails meanwhile).
                    r.overflow = true;
                    return None;
                }
                // Past the literal: too far back to replay; carry on.
                self.record = None;
            }
        }
        let (c, n) = self.look.pop_front()?;
        self.consumed += u64::from(n & LEN);
        if n & BAD != 0 {
            // (Set again for a replayed character, whose decoding set it the
            // first time.)
            self.bad_utf8 = true;
        }
        if c == '\n' {
            self.line += 1;
        }
        if let Some(r) = &mut self.record {
            r.chars.push((c, n));
            r.bytes += usize::from(n & LEN);
        }
        Some(c)
    }

    /// Start recording the input consumed from here on (unless a recording
    /// is under way), for a [`replay`](Self::replay), and mark the reader as
    /// inside the literal that asked for it ([`end_literal`](Self::end_literal)
    /// marks its end). The Turtle reader records from a short string's
    /// first raw line break, which upstream's lexer accepts: if the
    /// statement then fails, the literal was probably missing its closing
    /// quote, and the statement is replayed from that line break so the
    /// lines after it are read again rather than swallowed. At most
    /// [`MAX_LITERAL_SPAN`] bytes are held: a literal running further makes
    /// the input end (the statement fails and is replayed); a statement
    /// running further after its literal is not replayable any more.
    pub fn record_from(&mut self, line: usize) {
        match &mut self.record {
            Some(r) => r.in_literal = true,
            None => {
                self.record = Some(Recording {
                    chars: Vec::new(),
                    bytes: 0,
                    line,
                    in_literal: true,
                    overflow: false,
                })
            }
        }
    }

    /// The literal that started (or continued) the recording has ended.
    pub fn end_literal(&mut self) {
        if let Some(r) = &mut self.record {
            r.in_literal = false;
        }
    }

    /// Drop the recording (its statement parsed).
    pub fn drop_recording(&mut self) {
        self.record = None;
    }

    /// Put the recorded input back in front of the lookahead, as if it had
    /// never been consumed (lines and byte counts included), and end the
    /// recording. Returns the line the recording started on and whether the
    /// literal ran past [`MAX_LITERAL_SPAN`]; `None` when nothing was
    /// recorded.
    pub fn replay(&mut self) -> Option<(usize, bool)> {
        let r = self.record.take()?;
        for &(c, n) in r.chars.iter().rev() {
            self.look.push_front((c, n));
            self.consumed -= u64::from(n & LEN);
            if c == '\n' {
                self.line -= 1;
            }
        }
        Some((r.line, r.overflow))
    }

    /// Whether the input is exhausted.
    pub fn at_eof(&mut self) -> bool {
        self.peek().is_none()
    }

    /// Skip the rest of the current line, including its `\n` (upstream's
    /// `TurtleParser::discardLine`, its error recovery).
    pub fn discard_line(&mut self) {
        while let Some(c) = self.bump() {
            if c == '\n' {
                break;
            }
        }
    }
}

/// Length of the UTF-8 sequence a lead byte starts (0 = not a lead byte).
fn utf8_len(b0: u8) -> usize {
    match b0 {
        0xC2..=0xDF => 2,
        0xE0..=0xEF => 3,
        0xF0..=0xF4 => 4,
        _ => 0,
    }
}

/// A statement that could not be parsed (or not stored), as reported to a
/// [`StatementSink`] and written to the parse error log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyntaxError {
    /// 1-based line where the problem was detected.
    pub line: usize,
    /// What went wrong (single line).
    pub message: String,
    /// The parts of the statement read before the error (N-Triples surface
    /// forms), for the log's `(<s> <p> <o>)` context; may be empty.
    pub context: String,
}

/// The most characters of a [`SyntaxError`]'s context kept (the rest is
/// cut, `...` marking the cut): a statement's terms, expanded from prefixes
/// or a base, can be far longer than its text, and every failed statement
/// writes its context to the parse error log.
pub const MAX_CONTEXT_CHARS: usize = 200;

/// The most characters of a [`SyntaxError`]'s message kept.
pub const MAX_MESSAGE_CHARS: usize = 512;

impl SyntaxError {
    pub fn new(line: usize, message: impl Into<String>) -> SyntaxError {
        SyntaxError {
            line,
            message: one_line(&message.into(), MAX_MESSAGE_CHARS),
            context: String::new(),
        }
    }

    /// Set the context, cut to [`MAX_CONTEXT_CHARS`].
    pub fn with_context(mut self, context: impl Into<String>) -> SyntaxError {
        self.context = one_line(&context.into(), MAX_CONTEXT_CHARS);
        self
    }

    /// The error as a [`GStoreError::RdfParse`].
    pub fn to_error(&self) -> GStoreError {
        GStoreError::RdfParse {
            line: self.line,
            msg: self.message.clone(),
        }
    }

    /// From a [`GStoreError::RdfParse`] (other errors keep their text, line 0).
    pub fn from_error(e: &GStoreError) -> SyntaxError {
        match e {
            GStoreError::RdfParse { line, msg } => SyntaxError::new(*line, msg.as_str()),
            other => SyntaxError::new(0, other.to_string()),
        }
    }
}

/// Collapse a message onto one line (the error log counts lines) of at
/// most `max` characters (`...` marks a cut).
fn one_line(s: &str, max: usize) -> String {
    let s = match s.char_indices().nth(max) {
        Some((i, _)) => format!("{}...", &s[..i]),
        None => s.to_string(),
    };
    if s.contains(['\n', '\r']) {
        s.replace(['\n', '\r'], " ")
    } else {
        s
    }
}

/// The least bytes of RDF terms a statement or a document parsed whole may
/// expand to, whatever its size (see [`expansion_budget`]).
pub const MIN_EXPANSION_BYTES: usize = 64 << 20;

/// How many times its own size a statement or a document parsed whole may
/// expand to beyond [`MIN_EXPANSION_BYTES`] (see [`expansion_budget`]).
pub const EXPANSION_FACTOR: usize = 64;

/// The most bytes of RDF terms (the strings of the statements' quads) the
/// readers hold for `input_bytes` of input at once: one Turtle / TriG
/// statement, or a whole RDF/XML, JSON-LD or RDFa document. Each quad holds
/// its own copy of every expanded IRI, so a long prefix, namespace or base
/// IRI repeated by short prefixed names would otherwise make a small input
/// take memory without bound. Past the budget the statement (document)
/// fails.
pub fn expansion_budget(input_bytes: usize) -> usize {
    MIN_EXPANSION_BYTES.max(input_bytes.saturating_mul(EXPANSION_FACTOR))
}

/// Bounds the bytes of RDF terms a reader of whole documents (RDF/XML,
/// JSON-LD, RDFa) collects to the document's [`expansion_budget`].
#[derive(Debug)]
pub(crate) struct TermBudget {
    held: usize,
    budget: usize,
    over: bool,
}

impl Default for TermBudget {
    /// No bound.
    fn default() -> TermBudget {
        TermBudget {
            held: 0,
            budget: usize::MAX,
            over: false,
        }
    }
}

impl TermBudget {
    /// The budget of a document of `input_bytes`.
    pub(crate) fn for_input(input_bytes: usize) -> TermBudget {
        TermBudget {
            budget: expansion_budget(input_bytes),
            ..TermBudget::default()
        }
    }

    /// Count the terms of one more statement: `false` once the document is
    /// past its budget (the reader then keeps nothing more, and
    /// [`check`](Self::check) fails).
    pub(crate) fn admit(&mut self, terms: [&Term; 3]) -> bool {
        if !self.over {
            let bytes: usize = terms.iter().map(|t| t.heap_bytes()).sum();
            self.held = self.held.saturating_add(bytes);
            self.over = self.held > self.budget;
        }
        !self.over
    }

    /// The bytes still left before the document is past its budget (`0`
    /// once it is): a bound for a term built piece by piece, which can
    /// stop as soon as it is too long instead of after it was built
    /// (an RDF/XML `parseType="Literal"` value, round-3 review).
    pub(crate) fn remaining(&self) -> usize {
        if self.over {
            0
        } else {
            self.budget.saturating_sub(self.held)
        }
    }

    /// The document's whole budget, for error messages.
    pub(crate) fn budget(&self) -> usize {
        self.budget
    }

    /// `Err` when the document went past its budget.
    pub(crate) fn check(&self) -> Result<()> {
        if self.over {
            return Err(expansion_error(0, "the document", self.budget));
        }
        Ok(())
    }
}

/// The error of a statement or document past its [`expansion_budget`].
pub fn expansion_error(line: usize, what: &str, budget: usize) -> GStoreError {
    GStoreError::RdfParse {
        line,
        msg: format!(
            "{what} expands to more than {budget} bytes of RDF terms (long prefix, namespace \
             or base IRIs repeated by short names)"
        ),
    }
}

/// Where a streaming reader delivers its output.
pub trait StatementSink {
    /// The quads of one complete statement, in document order. The sink may
    /// drain `quads`; the reader clears it afterwards either way.
    fn statement(&mut self, quads: &mut Vec<Quad>) -> Result<()>;

    /// The 1-based line the next [`statement`](Self::statement) was read
    /// from (where it ends), for reports about its quads that only the sink
    /// can make (upstream's literal checks). Readers that know it call this
    /// just before `statement`; the default ignores it.
    fn at_line(&mut self, _line: usize) {}

    /// A statement that failed. `Err` stops the parse with that error
    /// (strict); `Ok` skips the statement and continues (tolerant).
    fn error(&mut self, err: SyntaxError) -> Result<()>;

    /// The most bytes one token (and one N-Triples / N-Quads line) may take
    /// (see [`default_max_token_bytes`]); readers ask once, when they
    /// start. The bulk loaders' sink answers
    /// [`ImportOptions::max_token_bytes`](crate::parser::import::ImportOptions).
    fn max_token_bytes(&self) -> usize {
        default_max_token_bytes()
    }
}

/// A strict sink collecting every quad (the plain `parse_*` APIs).
#[derive(Default)]
pub struct CollectQuads {
    pub quads: Vec<Quad>,
}

impl StatementSink for CollectQuads {
    fn statement(&mut self, quads: &mut Vec<Quad>) -> Result<()> {
        self.quads.append(quads);
        Ok(())
    }

    fn error(&mut self, err: SyntaxError) -> Result<()> {
        Err(err.to_error())
    }
}

/// Process-wide counter feeding [`unique_scope`].
static SCOPE_COUNTER: AtomicU64 = AtomicU64::new(0);

/// A fresh blank-node scope: `b` + 16 hex digits, unique across calls and —
/// mixing the clock, the process id and a random hasher key — across
/// processes, so two loads into one database never share a scope.
pub fn unique_scope() -> String {
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher, Hash, Hasher};
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let mut h = RandomState::new().build_hasher();
    nanos.hash(&mut h);
    std::process::id().hash(&mut h);
    SCOPE_COUNTER.fetch_add(1, Ordering::Relaxed).hash(&mut h);
    format!("b{:016x}", h.finish())
}

/// The prefix of a minted label in keep mode. An explicit label starting with
/// it is escaped (`genid-e…`) so it can never equal a minted one.
const KEEP_MINT_PREFIX: &str = "genid-";

/// How a reader names blank nodes; see the [module docs](self).
#[derive(Debug, Clone)]
pub struct BlankLabeler {
    /// `None`: keep or verbatim mode. `Some(scope)`: scoped mode (`scope` is
    /// ASCII alphanumeric, so it is recovered unambiguously from a label).
    scope: Option<String>,
    /// Keep mode only: an extra discriminator for minted labels (see
    /// [`keep_with_suffix`](Self::keep_with_suffix)).
    suffix: String,
    /// Verbatim mode: explicit labels exactly as written, minted ones
    /// `<mint_scope>-<n>` under a fresh unique scope.
    mint_scope: Option<String>,
    next: u64,
}

impl Default for BlankLabeler {
    fn default() -> BlankLabeler {
        BlankLabeler::keep()
    }
}

impl BlankLabeler {
    /// Keep mode: explicit labels as written (one starting `genid-` escaped
    /// to `genid-e…`), minted ones `genid-<n>`. Deterministic; what the plain
    /// `parse_*` APIs use.
    pub fn keep() -> BlankLabeler {
        BlankLabeler {
            scope: None,
            suffix: String::new(),
            mint_scope: None,
            next: 0,
        }
    }

    /// Keep mode whose minted labels are `genid-<n>-<suffix>` (`suffix`
    /// reduced to ASCII alphanumerics), so two documents parsed separately
    /// into one graph mint distinct nodes.
    pub fn keep_with_suffix(suffix: &str) -> BlankLabeler {
        BlankLabeler {
            suffix: alnum(suffix),
            ..BlankLabeler::keep()
        }
    }

    /// Verbatim mode: explicit labels exactly as written (no escaping), minted
    /// ones `<fresh scope>-<n>` — so a document may name stored blank nodes
    /// (a removal file exported from the database), while its anonymous nodes
    /// match nothing stored.
    pub fn verbatim() -> BlankLabeler {
        BlankLabeler {
            mint_scope: Some(unique_scope()),
            ..BlankLabeler::keep()
        }
    }

    /// Scoped mode with a fresh [`unique_scope`].
    pub fn fresh_scope() -> BlankLabeler {
        BlankLabeler::scoped(&unique_scope())
    }

    /// Scoped mode under `scope` (reduced to ASCII alphanumerics; empty → `b`):
    /// explicit `_:x` becomes `<scope>_x`, a minted node `<scope>-<n>`.
    pub fn scoped(scope: &str) -> BlankLabeler {
        let mut s = alnum(scope);
        if s.is_empty() {
            s.push('b');
        }
        BlankLabeler {
            scope: Some(s),
            ..BlankLabeler::keep()
        }
    }

    /// Whether explicit labels of a non-minting reader stay as written (keep
    /// and verbatim modes).
    pub fn is_keep(&self) -> bool {
        self.scope.is_none()
    }

    /// The scope (scoped mode).
    pub fn scope(&self) -> Option<&str> {
        self.scope.as_deref()
    }

    /// The stored label for an explicit `_:label` of a reader that also mints
    /// labels. A label outside BLANK_NODE_LABEL (a JSON-LD `"_:a b"`, an
    /// RDF/XML `rdf:nodeID` ending in `.`, an RDFa `_:` CURIE holding a
    /// control character) is first made one by
    /// [`safe_blank_label`](crate::model::term::safe_blank_label), so every
    /// stored label reads back (review parser#1).
    pub fn explicit(&self, label: &str) -> String {
        let label = &*crate::model::term::safe_blank_label(label);
        match (&self.scope, &self.mint_scope) {
            (Some(s), _) => format!("{s}_{label}"),
            (None, Some(_)) => label.to_string(),
            (None, None) if label.starts_with(KEEP_MINT_PREFIX) => {
                format!("{KEEP_MINT_PREFIX}e{label}")
            }
            (None, None) => label.to_string(),
        }
    }

    /// The stored label for an explicit `_:label` of a reader that never mints
    /// (N-Triples / N-Quads): verbatim unless scoped.
    pub fn explicit_verbatim(&self, label: &str) -> String {
        match &self.scope {
            Some(s) => format!("{s}_{label}"),
            None => label.to_string(),
        }
    }

    /// A fresh label for an anonymous node.
    pub fn fresh(&mut self) -> String {
        let n = self.next;
        self.next += 1;
        match (&self.scope, &self.mint_scope) {
            (Some(s), _) | (None, Some(s)) => format!("{s}-{n}"),
            (None, None) if self.suffix.is_empty() => format!("{KEEP_MINT_PREFIX}{n}"),
            (None, None) => format!("{KEEP_MINT_PREFIX}{n}-{}", self.suffix),
        }
    }
}

fn alnum(s: &str) -> String {
    s.chars().filter(char::is_ascii_alphanumeric).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufReader, Read};

    /// A reader handing out at most `chunk` bytes per `read`.
    struct Trickle<'a> {
        data: &'a [u8],
        chunk: usize,
    }

    impl Read for Trickle<'_> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let n = self.chunk.min(buf.len()).min(self.data.len());
            buf[..n].copy_from_slice(&self.data[..n]);
            self.data = &self.data[n..];
            Ok(n)
        }
    }

    fn decode_all(data: &[u8], chunk: usize) -> (String, bool) {
        let r = BufReader::with_capacity(chunk.max(1), Trickle { data, chunk });
        let mut src = CharSource::new(r);
        let mut out = String::new();
        while let Some(c) = src.bump() {
            out.push(c);
        }
        (out, src.take_bad_utf8())
    }

    #[test]
    fn multibyte_characters_split_across_refills_are_reassembled() {
        let text = "aé漢😀b\nü";
        for chunk in 1..6 {
            let (out, bad) = decode_all(text.as_bytes(), chunk);
            assert_eq!(out, text, "chunk {chunk}");
            assert!(!bad);
        }
    }

    #[test]
    fn invalid_utf8_becomes_replacement_and_is_flagged() {
        let (out, bad) = decode_all(b"a\xffb\xe6\x97", 2);
        assert_eq!(out, "a\u{FFFD}b\u{FFFD}");
        assert!(bad);
    }

    #[test]
    fn an_invalid_lead_byte_at_a_window_boundary_swallows_nothing_after_it() {
        // Latin-1 'é' (0xE6) in a literal: the bytes after it are ASCII, so
        // they must survive whatever the window size.
        let data = b"<s> <p> \"ab\xe6\" .\n<s1> <p> <o1> .\n";
        let want = "<s> <p> \"ab\" .\n<s1> <p> <o1> .\n";
        for chunk in 1..data.len() + 1 {
            let (out, bad) = decode_all(data, chunk);
            assert!(bad, "chunk {chunk}");
            assert_eq!(out.replace('\u{FFFD}', ""), want, "chunk {chunk}");
        }
    }

    #[test]
    fn lines_lookahead_and_consumed_bytes() {
        let mut src = CharSource::new("ab\ncé".as_bytes());
        assert_eq!(src.peek_at(3), Some('c'));
        assert_eq!(src.lookahead_len(), 4);
        assert_eq!(src.consumed_bytes(), 0);
        src.discard_line();
        assert_eq!(src.line(), 2);
        assert_eq!(src.consumed_bytes(), 3);
        assert_eq!(src.bump(), Some('c'));
        assert_eq!(src.bump(), Some('é'));
        assert_eq!(src.consumed_bytes(), 6);
        assert!(src.at_eof());
    }

    #[test]
    fn labeler_modes_are_collision_free_and_round_trip() {
        let mut keep = BlankLabeler::keep();
        assert_eq!(keep.explicit("b0"), "b0");
        assert_eq!(keep.fresh(), "genid-0");
        assert_eq!(keep.explicit("genid-0"), "genid-egenid-0");
        let mut sfx = BlankLabeler::keep_with_suffix("g~1");
        assert_eq!(sfx.fresh(), "genid-0-g1");
        let mut sc = BlankLabeler::scoped("S1");
        assert_eq!(sc.explicit("x"), "S1_x");
        assert_eq!(sc.fresh(), "S1-0");
        let a = unique_scope();
        let b = unique_scope();
        assert_ne!(a, b);
        assert_eq!(a.len(), 17);
        for l in [sc.fresh(), sc.explicit("a.b"), keep.fresh(), a] {
            let t = crate::parser::ntriples::parse_term(&format!("_:{l}")).unwrap();
            assert_eq!(t, crate::model::Term::Blank(l));
        }
    }
}
