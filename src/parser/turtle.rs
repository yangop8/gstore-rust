//! Turtle and TriG reader (streaming).
//!
//! gStore's `RDFParser` accepts Turtle as well as N-Triples; several bundled
//! datasets (e.g. `data/lubm/lubm.nt`) are actually Turtle — they open with
//! `@prefix` directives and use prefixed names (`rdf:type`, `ub:University`).
//!
//! Since N-Triples is a syntactic subset of Turtle, this parser is the primary
//! RDF importer. The supported subset covers what real gStore datasets use:
//!
//! * `@prefix p: <iri> .` / `@base <iri> .` (and SPARQL-style `PREFIX`/`BASE`)
//! * prefixed names `p:local`, the `a` keyword (= rdf:type)
//! * predicate-object lists (`;`) and object lists (`,`)
//! * IRIs, blank nodes, plain/typed/lang literals, numeric & boolean literals
//!   (numbers are the grammar's `INTEGER` / `DECIMAL` / `DOUBLE` terminals,
//!   longest match: `1.e5` is a double, `1e` or `1.5.5` a syntax error)
//! * prefixes with inner dots (`ex.v2:`, `PN_PREFIX`)
//! * `[ … ]` blank-node property lists and `( … )` collections (lowered to an
//!   `rdf:first`/`rdf:rest`/`rdf:nil` chain), including nesting
//! * with [`parse_reader_trig`], TriG graph blocks (see [`crate::parser::trig`])
//!
//! # Streaming
//!
//! The reader pulls characters from a [`BufRead`] through a
//! [`CharSource`]: memory holds the
//! reader's buffer, a few characters of lookahead and the statement being
//! parsed — never the document. Each completed statement's triples go to a
//! [`StatementSink`] (inside a TriG block too, so one huge graph block is not
//! buffered either). One token — a string, IRI, name, number or language
//! tag — may take at most [`StatementSink::max_token_bytes`] (64 MiB by
//! default): a longer one fails its statement once the reader has read that
//! much of it, and the reader moves past it without holding the rest.
//!
//! A statement in the plainest form N-Triples has — absolute terms written
//! out, no escape, no blank node, all on one line — is taken straight from
//! the read buffer (`plain_statement`) instead of character by character:
//! that is nearly every line of a dump. The general reader below stays the
//! only definition of the language: the shortcut accepts a part of it, gives
//! the same terms there, and consumes nothing of what it does not accept.
//!
//! # Errors and recovery
//!
//! A statement that does not parse is reported to the sink. A strict sink
//! stops the parse there. A tolerant sink lets it go on the way upstream
//! gStore's `TurtleParser` recovers (`RDFParser::parseFile` +
//! `TurtleParser::discardLine`): the statement's triples are dropped, the rest
//! of the line the error was detected on is skipped, and parsing resumes at
//! the next line (still inside the current TriG block, if any).
//!
//! Invalid UTF-8 fails the statement it is read in. Inside a comment, which
//! is whitespace, it is an error of the comment's line of its own: the
//! statements around the comment still load (a strict sink stops there).
//!
//! # Extension: line breaks in short strings
//!
//! Like upstream's lexer (`TurtleParser::Lexer::lexString`), a `"…"` /
//! `'…'` string may contain a raw line break (W3C Turtle allows them only in
//! `"""…"""` strings). The exporters never write one (they escape `\n` /
//! `\r`). Recovery stays per line: a statement whose short string ran
//! across a line break and that then fails — a missing closing quote,
//! usually — is reported on the literal's line and read again from its line
//! break, so the next lines are not swallowed (upstream loses them). A short
//! string may run on for at most
//! [`MAX_LITERAL_SPAN`](crate::parser::stream::MAX_LITERAL_SPAN) (256 KiB)
//! after its first line break; one that reaches the end of the input or
//! runs further is an error of its statement too.
//!
//! # Extension: lenient local names
//!
//! Like upstream's lexer, which ends a prefixed name only at whitespace or
//! one of `[](),;:.`, a local name may also contain `/ # ? = & ~ ! $ * + @`
//! (`ex:a/b`, `ex:page#top`) — strict Turtle requires a `\` escape for them.
//! A `#` *inside* a name is therefore part of it (`ex:a#b`); a comment starts
//! at a `#` after whitespace. Standard `:` in local names, `%HH` and `\`
//! escapes are accepted too. This applies to the RDF loader only, not to
//! SPARQL, which has its own lexer.

use std::collections::HashMap;
use std::io::{BufRead, BufReader};
use std::ops::Range;
use std::path::Path;

use crate::error::{GStoreError, Result};
use crate::model::{Term, Triple};
use crate::parser::nquads::Quad;
use crate::parser::sparql::ast::{xsd, RDF_TYPE};
use crate::parser::stream::{
    expansion_budget, expansion_error, token_too_long, BlankLabeler, CharSource, CollectQuads,
    StatementSink, SyntaxError, DEFAULT_WINDOW, MAX_LOOKAHEAD,
};

/// Parse a Turtle document into triples.
pub fn parse_str(content: &str) -> Result<Vec<Triple>> {
    collect(content.as_bytes(), BlankLabeler::keep(), false)
}

/// Like [`parse_str`], but mints anonymous blank nodes as
/// `genid-<n>-<bnode_scope>` (see [`BlankLabeler::keep_with_suffix`]). A
/// caller that parses several documents into one graph passes a distinct
/// scope per document so their anonymous `[ … ]` / `( … )` nodes stay
/// distinct instead of both restarting at `genid-0`. Explicit labels are kept
/// (one starting `genid-` is escaped, so a minted label never collides with
/// an explicit blank node either).
pub fn parse_str_scoped(content: &str, bnode_scope: &str) -> Result<Vec<Triple>> {
    collect(
        content.as_bytes(),
        BlankLabeler::keep_with_suffix(bnode_scope),
        false,
    )
}

/// Parse a Turtle file into triples (streamed from disk).
pub fn parse_file<P: AsRef<Path>>(path: P) -> Result<Vec<Triple>> {
    let file = std::fs::File::open(path)?;
    collect(
        BufReader::with_capacity(DEFAULT_WINDOW, file),
        BlankLabeler::keep(),
        false,
    )
}

fn collect<R: BufRead>(reader: R, labels: BlankLabeler, trig: bool) -> Result<Vec<Triple>> {
    let mut sink = CollectQuads::default();
    run(reader, labels, trig, &mut sink)?;
    Ok(sink.quads.into_iter().map(Quad::into_triple).collect())
}

/// Stream a Turtle document from `reader` into `sink`, one statement at a
/// time (every quad's graph is `None`). Blank nodes are named by `labels`.
pub fn parse_reader<R: BufRead>(
    reader: R,
    labels: BlankLabeler,
    sink: &mut dyn StatementSink,
) -> Result<()> {
    run(reader, labels, false, sink)
}

/// Stream a TriG document from `reader` into `sink`: Turtle plus `{ … }`,
/// `<g> { … }` and `GRAPH <g> { … }` blocks, whose statements carry the
/// block's graph label.
pub fn parse_reader_trig<R: BufRead>(
    reader: R,
    labels: BlankLabeler,
    sink: &mut dyn StatementSink,
) -> Result<()> {
    run(reader, labels, true, sink)
}

fn run<R: BufRead>(
    reader: R,
    labels: BlankLabeler,
    trig: bool,
    sink: &mut dyn StatementSink,
) -> Result<()> {
    Parser::new(reader, labels, trig, sink.max_token_bytes()).run(sink)
}

/// [`parse_reader`] (`trig`: [`parse_reader_trig`]) with the shortcut for
/// plain statements on or off, and how many statements it took and how many
/// it was tried on: for the tests that compare the two.
#[cfg(test)]
pub(crate) fn parse_reader_counted<R: BufRead>(
    reader: R,
    trig: bool,
    plain: bool,
    sink: &mut dyn StatementSink,
) -> (Result<()>, [usize; 2]) {
    let mut p = Parser::new(reader, BlankLabeler::keep(), trig, sink.max_token_bytes());
    p.plain = plain;
    let result = p.run(sink);
    (result, [p.plain_taken, p.plain_tried])
}

struct Parser<R> {
    src: CharSource<R>,
    prefixes: HashMap<String, String>,
    base: Option<String>,
    /// The triples of the statement being parsed (as quads of `graph`).
    out: Vec<Quad>,
    /// TriG: the graph of the block being read (`None` = default graph).
    graph: Option<Term>,
    /// TriG: inside a `{ … }` block.
    in_block: bool,
    /// TriG: inside a block whose label could not be read (an error on the
    /// line that opened it). Its statements are reported as errors rather
    /// than filed under a graph the document does not name.
    skip_block: bool,
    trig: bool,
    labels: BlankLabeler,
    /// Current `[ … ]` / `( … )` nesting depth, bounded by `MAX_NESTING_DEPTH` so
    /// adversarially deep input errors out instead of overflowing the stack.
    depth: usize,
    /// Subject / predicate / object of the current statement, for the error
    /// log context.
    ctx: [Option<Term>; 3],
    /// Where the current statement began ([`CharSource::consumed_bytes`]).
    stmt_start: u64,
    /// Bytes of RDF terms the current statement holds (its quads, the items
    /// of its collections), bounded by [`expansion_budget`].
    held: usize,
    /// The most bytes one token (a literal, IRI, name, number, language
    /// tag) may take ([`StatementSink::max_token_bytes`]).
    max_token: usize,
    /// The line of a comment holding invalid UTF-8, found while skipping
    /// whitespace: reported on its own, not charged to the statement around
    /// or after it (review parser#12).
    bad_comment: Option<usize>,
    /// Take plain statements from the read buffer ([`plain_statement`]).
    /// Always on; the tests compare the general reader alone.
    plain: bool,
    /// When to try (see [`Parser::take_plain`]): how many looks in vain the
    /// plain statements so far have paid for, how many statements the last
    /// pause between two tries lets pass, and how many of those are left.
    plain_credit: u32,
    plain_pause: u32,
    plain_wait: u32,
    /// How many statements were taken that way, and how many tries it took.
    #[cfg(test)]
    plain_taken: usize,
    #[cfg(test)]
    plain_tried: usize,
}

/// The `rdf:` namespace base (for collection `rdf:first`/`rest`/`nil`).
const RDF_NS: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#";

/// Maximum `[ … ]` / `( … )` nesting depth (guards the recursive term parser
/// against a stack overflow on pathological input, mirroring the JSON-LD reader).
const MAX_NESTING_DEPTH: usize = 256;

/// A character a (strict Turtle) local name may continue with.
fn is_std_local_char(c: char) -> bool {
    c.is_alphanumeric()
        || matches!(c, '_' | '-' | ':' | '%' | '\u{00B7}')
        || (!c.is_ascii() && !c.is_whitespace() && !c.is_control())
}

/// A character a local name may contain in the lenient loader (see the
/// module docs): the standard ones plus upstream's extras.
fn is_lenient_local_char(c: char) -> bool {
    is_std_local_char(c)
        || matches!(
            c,
            '/' | '#' | '?' | '=' | '&' | '~' | '!' | '$' | '*' | '+' | '@'
        )
}

/// A character a blank node label may contain besides `.`.
fn is_blank_label_char(c: char) -> bool {
    // The shared rule of every reader (review parser#1).
    crate::model::term::is_blank_label_char(c)
}

/// A character that ends a prefixed name or keyword (besides whitespace).
fn is_term_separator(c: char) -> bool {
    c == '.' || is_term_separator_not_dot(c)
}

fn is_term_separator_not_dot(c: char) -> bool {
    matches!(
        c,
        ';' | ',' | '(' | ')' | '[' | ']' | '{' | '}' | '<' | '"' | '\''
    )
}

/// A character a prefix may continue with after a `.` (PN_CHARS, leniently:
/// any non-ASCII character that is not whitespace or a control).
fn is_prefix_char(c: char) -> bool {
    c.is_alphanumeric()
        || matches!(c, '_' | '-' | '\u{00B7}')
        || (!c.is_ascii() && !c.is_whitespace() && !c.is_control())
}

/// Characters a `\`-escape may produce in a local name (`PN_LOCAL_ESC`).
const LOCAL_ESCAPES: &str = "_~.-!$&'()*+,;=/?#@%";

/// How many looks in vain one [`plain_statement`] taken pays for (see
/// [`Parser::take_plain`]): taking it saves about four fifths of reading it,
/// a look in vain costs up to a fifth.
const PLAIN_PAYS: u32 = 4;

/// The text between the `<` at `at` and its `>`: an IRI written without
/// escapes, spaces or control characters.
fn plain_iri(input: &[u8], at: usize) -> Option<Range<usize>> {
    if *input.get(at)? != b'<' {
        return None;
    }
    let start = at + 1;
    let len = input[start..]
        .iter()
        .position(|&b| b <= b' ' || b == b'>' || b == b'\\')?;
    (input[start + len] == b'>').then_some(start..start + len)
}

/// The text between the `"` at `at` and the closing one: a short string
/// without escapes or line breaks. (An empty string and a further quote is
/// the start of a long one.)
fn plain_string(input: &[u8], at: usize) -> Option<Range<usize>> {
    let start = at + 1;
    let len = input[start..]
        .iter()
        .position(|&b| matches!(b, b'"' | b'\\' | b'\n' | b'\r'))?;
    let end = start + len;
    (input[end] == b'"' && (len > 0 || input.get(end + 1) != Some(&b'"'))).then_some(start..end)
}

/// The first position from `at` that holds neither a blank nor a tab.
fn skip_blanks(input: &[u8], at: usize) -> usize {
    let rest = input.get(at..).unwrap_or_default();
    at + rest
        .iter()
        .position(|b| !matches!(b, b' ' | b'\t'))
        .unwrap_or(rest.len())
}

/// The statement `input` starts with and its length (up to its `.`), if it
/// is a plain N-Triples one:
///
/// ```text
/// <iri> <iri> (<iri> | "text" | "text"@lang | "text"^^<iri>) .
/// ```
///
/// with only blanks and tabs between the terms, no escape and no line break.
/// `None` for everything else, valid or not — prefixed names, blank nodes,
/// numbers, comments, invalid UTF-8, a language tag that is not one, a
/// statement `input` does not hold to its end. That includes the character
/// after the `.`, which the general reader looks at too: a digit makes the
/// `.` part of a number, and one of several bytes may be cut off by the end
/// of `input`. So the general reader decides (and words the error) wherever
/// there is anything to decide.
///
/// The caller must have no base IRI in force. The terms are then the text
/// between the delimiters, as [`Parser::parse_iriref`] and
/// [`Parser::parse_literal`] build them; their size is below that of the
/// text, which keeps the statement within its [`expansion_budget`].
///
/// The scan stops at the first byte that does not fit. It never looks
/// further than the line it started on, and never past what the general
/// reader has to read next anyway, so a document it accepts nothing of costs
/// one look at the start of each statement.
fn plain_statement(input: &[u8]) -> Option<(Quad, usize)> {
    /// Where the object's parts are.
    enum Object {
        Iri(Range<usize>),
        Literal {
            value: Range<usize>,
            datatype: Option<Range<usize>>,
            lang: Option<Range<usize>>,
        },
    }
    let subject = plain_iri(input, 0)?;
    let predicate = plain_iri(input, skip_blanks(input, subject.end + 1))?;
    let at = skip_blanks(input, predicate.end + 1);
    let (object, end) = match *input.get(at)? {
        b'<' => {
            let iri = plain_iri(input, at)?;
            let end = iri.end + 1;
            (Object::Iri(iri), end)
        }
        b'"' => {
            let value = plain_string(input, at)?;
            let mut end = value.end + 1;
            let (mut datatype, mut lang) = (None, None);
            match *input.get(end)? {
                b'@' => {
                    let start = end + 1;
                    let len = input[start..]
                        .iter()
                        .position(|b| !(b.is_ascii_alphanumeric() || *b == b'-'))?;
                    end = start + len;
                    lang = Some(start..end);
                }
                b'^' if input.get(end + 1) == Some(&b'^') => {
                    let iri = plain_iri(input, end + 2)?;
                    end = iri.end + 1;
                    datatype = Some(iri);
                }
                _ => {}
            }
            let literal = Object::Literal {
                value,
                datatype,
                lang,
            };
            (literal, end)
        }
        _ => return None,
    };
    let dot = skip_blanks(input, end);
    let after = *input.get(dot + 1)?;
    if input[dot] != b'.' || !after.is_ascii() || after.is_ascii_digit() {
        return None;
    }
    // The delimiters are ASCII: they are boundaries of the text too.
    let text = std::str::from_utf8(&input[..dot]).ok()?;
    let owned = |part: Range<usize>| text[part].to_string();
    let object = match object {
        Object::Iri(iri) => Term::Iri(owned(iri)),
        Object::Literal {
            value,
            datatype,
            lang,
        } => {
            if let Some(tag) = &lang {
                if !crate::model::term::is_valid_lang_tag(&text[tag.clone()]) {
                    return None;
                }
            }
            Term::Literal {
                value: owned(value),
                datatype: datatype.map(owned),
                lang: lang.map(owned),
            }
        }
    };
    let quad = Quad::new(
        Term::Iri(owned(subject)),
        Term::Iri(owned(predicate)),
        object,
        None,
    );
    Some((quad, dot + 1))
}

impl<R: BufRead> Parser<R> {
    fn new(reader: R, labels: BlankLabeler, trig: bool, max_token: usize) -> Parser<R> {
        Parser {
            src: CharSource::new(reader),
            prefixes: HashMap::new(),
            base: None,
            out: Vec::new(),
            graph: None,
            in_block: false,
            skip_block: false,
            trig,
            labels,
            depth: 0,
            ctx: [None, None, None],
            stmt_start: 0,
            held: 0,
            max_token,
            bad_comment: None,
            plain: true,
            plain_credit: PLAIN_PAYS,
            plain_pause: 0,
            plain_wait: 0,
            #[cfg(test)]
            plain_taken: 0,
            #[cfg(test)]
            plain_tried: 0,
        }
    }

    /// Read a [`plain_statement`] into `out`, if the next statement is one
    /// that the read buffer holds whole. `false`: nothing but white space
    /// was consumed. No token of it can be longer than the statement, so the
    /// scan is given no more than the most one token may take: a longer
    /// statement is left to the general reader and its checks.
    ///
    /// Looks in vain must not cost more than plain statements save. So each
    /// plain one pays for [`PLAIN_PAYS`] of them, at most 64 in store; with
    /// none left the reader lets 1, 3, 7, … and at last 63 statements pass
    /// between two looks, until it finds a plain one again. A document of
    /// `;` lists, or one full of escapes, then pays next to nothing for a
    /// shortcut it has no use for, and one that mixes both kinds of
    /// statement still has its plain ones taken.
    fn take_plain(&mut self) -> bool {
        if !self.plain || self.in_block || self.base.is_some() {
            return false;
        }
        if self.plain_wait > 0 {
            self.plain_wait -= 1;
            return false;
        }
        let taken = self.src.take_undecoded(|input| {
            let (quad, len) = plain_statement(&input[..input.len().min(self.max_token)])?;
            self.out.push(quad);
            Some(len)
        });
        #[cfg(test)]
        {
            self.plain_tried += 1;
            self.plain_taken += usize::from(taken);
        }
        if taken {
            self.plain_credit = (self.plain_credit + PLAIN_PAYS).min(64);
            self.plain_pause = 0;
        } else if self.plain_credit > 0 {
            self.plain_credit -= 1;
        } else {
            self.plain_pause = (self.plain_pause * 2 + 1).min(63);
            self.plain_wait = self.plain_pause;
        }
        taken
    }

    /// Drive the parse: one statement at a time into `sink`.
    fn run(&mut self, sink: &mut dyn StatementSink) -> Result<()> {
        loop {
            self.ctx = [None, None, None];
            self.stmt_start = self.src.consumed_bytes();
            self.held = 0;
            // The previous statement parsed (or was replayed): nothing of it
            // is needed any more.
            self.src.drop_recording();
            if self.take_plain() {
                sink.at_line(self.src.line());
                sink.statement(&mut self.out)?;
                self.out.clear();
                continue;
            }
            let item = self.next_item();
            if let Some(e) = self.src.take_io_error() {
                return Err(e.into());
            }
            // A comment with invalid UTF-8 is an error of its own line; the
            // statement around or after it still counts (review parser#12:
            // the next statement used to fail in its place).
            if let Some(line) = self.bad_comment.take() {
                sink.error(SyntaxError::new(line, "invalid UTF-8 in a comment"))?;
            }
            let item = match item {
                // Decoded as U+FFFD: the statement is not what the file says.
                Ok(_) if self.src.take_bad_utf8() => Err(self.err("invalid UTF-8")),
                other => other,
            };
            match item {
                Ok(true) if self.skip_block && !self.out.is_empty() => {
                    self.out.clear();
                    let e = self.err("statement in a graph block whose label could not be read");
                    sink.error(SyntaxError::from_error(&e).with_context(self.context()))?;
                }
                Ok(true) => {
                    if !self.out.is_empty() {
                        sink.at_line(self.src.line());
                        sink.statement(&mut self.out)?;
                        self.out.clear();
                    }
                }
                Ok(false) => return Ok(()),
                Err(e) => {
                    self.out.clear();
                    self.depth = 0;
                    // A short string ran across a line break and the
                    // statement then failed: its closing quote was probably
                    // missing. Read the input again from that line break, so
                    // the error costs the literal's line only.
                    let e = match self.src.replay() {
                        Some((line, overflow)) => literal_span_error(&e, line, overflow),
                        None => e,
                    };
                    sink.error(SyntaxError::from_error(&e).with_context(self.context()))?;
                    // Tolerant: resynchronise at the next line.
                    self.resync();
                    self.src.take_bad_utf8();
                }
            }
        }
    }

    /// The current statement's subject / predicate / object, for the log.
    fn context(&self) -> String {
        self.ctx
            .iter()
            .flatten()
            .map(Term::to_string)
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// Leave a TriG block.
    fn close_block(&mut self) {
        self.in_block = false;
        self.skip_block = false;
        self.graph = None;
    }

    /// After a failed statement: skip the rest of the line (upstream's
    /// `discardLine`). The parser stops outside any string or IRI when it
    /// fails (see [`Parser::skip_rest_of_literal`]), so in TriG the skipped
    /// text can be scanned for block boundaries (outside strings, IRIs and
    /// comments):
    ///
    /// * inside a block, a `}` still closes it, and parsing resumes right
    ///   after it — otherwise one bad statement on a block's last line would
    ///   pull everything after the block into it;
    /// * outside one, a `{` still opens one, under the label written before
    ///   it — otherwise the block's statements would land in the default
    ///   graph. A label that cannot be read makes the block's statements
    ///   errors (see [`Parser::skip_block`]).
    fn resync(&mut self) {
        if !self.trig {
            self.src.discard_line();
            return;
        }
        let in_block = self.in_block;
        let mut quote: Option<char> = None;
        let mut in_iri = false;
        // The token being scanned and the one before it (outside strings),
        // for the label of a block opened on this line.
        let mut token = String::new();
        let mut prev = String::new();
        while let Some(c) = self.src.bump() {
            let outside = quote.is_none() && !in_iri;
            match c {
                '\n' => return,
                '\\' if quote.is_some() => {
                    if self.src.peek() != Some('\n') {
                        self.src.bump();
                    }
                    continue;
                }
                '"' | '\'' if !in_iri => match quote {
                    Some(q) if q == c => quote = None,
                    None => quote = Some(c),
                    Some(_) => {}
                },
                '<' if quote.is_none() => in_iri = true,
                '>' if in_iri => in_iri = false,
                '#' if outside => {
                    self.src.discard_line();
                    return;
                }
                '}' if outside && in_block => {
                    self.close_block();
                    return;
                }
                '{' if outside && !in_block => {
                    let label = if token.is_empty() { prev } else { token };
                    self.in_block = true;
                    match self.block_label(&label) {
                        Some(graph) => self.graph = graph,
                        None => self.skip_block = true,
                    }
                    return;
                }
                _ => {}
            }
            if outside && c.is_whitespace() {
                if !token.is_empty() {
                    prev = std::mem::take(&mut token);
                }
            } else if token.len() < 4096 {
                token.push(c);
            }
        }
    }

    /// The graph of a block opened by `{` after `text` (found while skipping
    /// a bad line): `Some(None)` for the default graph (`… . {`), `None` when
    /// `text` is not a graph label.
    fn block_label(&mut self, text: &str) -> Option<Option<Term>> {
        if text == "." {
            return Some(None);
        }
        if text == "[]" {
            return Some(Some(self.fresh_blank()));
        }
        if let Some(iri) = text.strip_prefix('<').and_then(|t| t.strip_suffix('>')) {
            if iri
                .chars()
                .any(|c| c <= ' ' || matches!(c, '<' | '>' | '\\'))
            {
                return None;
            }
            return Some(Some(Term::Iri(self.resolve_iri(iri))));
        }
        if let Some(label) = text.strip_prefix("_:") {
            let ok = !label.is_empty()
                && !label.ends_with('.')
                && label
                    .chars()
                    .all(|c| c.is_alphanumeric() || matches!(c, '_' | '-' | '.'));
            return ok.then(|| Some(Term::Blank(self.labels.explicit(label))));
        }
        let (prefix, local) = text.split_once(':')?;
        if local.ends_with('.') || !local.chars().all(is_lenient_local_char) {
            return None;
        }
        let ns = self.prefixes.get(prefix)?;
        Some(Some(Term::Iri(format!("{ns}{local}"))))
    }

    /// Mint a fresh blank node for an anonymous construct.
    fn fresh_blank(&mut self) -> Term {
        Term::Blank(self.labels.fresh())
    }

    fn err(&self, msg: impl Into<String>) -> GStoreError {
        GStoreError::RdfParse {
            line: self.src.line(),
            msg: msg.into(),
        }
    }

    fn peek(&mut self) -> Option<char> {
        self.src.peek()
    }
    fn peek2(&mut self) -> Option<char> {
        self.src.peek_at(1)
    }
    fn bump(&mut self) -> Option<char> {
        self.src.bump()
    }

    fn skip_ws(&mut self) {
        loop {
            match self.peek() {
                Some(c) if c.is_whitespace() => {
                    self.bump();
                }
                Some('#') => {
                    // Checked on its own for invalid UTF-8 (see
                    // `bad_comment`): what the statement read before keeps
                    // its own flag.
                    let before = self.src.take_bad_utf8();
                    let line = self.src.line();
                    while let Some(c) = self.peek() {
                        if c == '\n' {
                            break;
                        }
                        self.bump();
                    }
                    if self.src.take_bad_utf8() {
                        self.bad_comment.get_or_insert(line);
                    }
                    if before {
                        self.src.flag_bad_utf8();
                    }
                }
                _ => break,
            }
        }
    }

    fn eof(&mut self) -> bool {
        self.src.at_eof()
    }

    /// Emit one triple of the current statement (in the current graph).
    fn emit(&mut self, s: Term, p: Term, o: Term) -> Result<()> {
        let q = Quad::new(s, p, o, self.graph.clone());
        self.charge(q.heap_bytes())?;
        self.out.push(q);
        Ok(())
    }

    /// `Err` when a token being read has grown to `len` bytes, past the
    /// limit of one token ([`StatementSink::max_token_bytes`]; review
    /// parser#5: an unterminated `"""` string or a newline-free IRI was
    /// held whole, however long).
    fn check_token(&self, len: usize, what: &str) -> Result<()> {
        if len > self.max_token {
            return Err(token_too_long(self.src.line(), what, self.max_token));
        }
        Ok(())
    }

    /// Count `bytes` more of RDF terms held for the current statement: an
    /// error past its [`expansion_budget`] (so a long prefix repeated by a
    /// long object list cannot take memory without bound).
    fn charge(&mut self, bytes: usize) -> Result<()> {
        self.held = self.held.saturating_add(bytes);
        let read = self.src.consumed_bytes().saturating_sub(self.stmt_start);
        let budget = expansion_budget(usize::try_from(read).unwrap_or(usize::MAX));
        if self.held > budget {
            return Err(expansion_error(self.src.line(), "the statement", budget));
        }
        Ok(())
    }

    /// Whether the next characters spell `word` (ASCII, case-insensitive)
    /// followed by a character `boundary` accepts.
    fn keyword_ahead(&mut self, word: &str, boundary: fn(char) -> bool) -> bool {
        for (i, w) in word.chars().enumerate() {
            match self.src.peek_at(i) {
                Some(c) if c.eq_ignore_ascii_case(&w) => {}
                _ => return false,
            }
        }
        self.src.peek_at(word.len()).is_some_and(boundary)
    }

    /// Parse the next top-level item: a directive, a statement, or (TriG) a
    /// block boundary. `Ok(false)` at the end of the input.
    fn next_item(&mut self) -> Result<bool> {
        self.skip_ws();
        if self.eof() {
            if self.in_block {
                self.close_block();
                return Err(self.err("unterminated graph block (missing '}')"));
            }
            return Ok(false);
        }
        if self.in_block {
            if self.peek() == Some('}') {
                self.bump();
                self.close_block();
                // An optional `.` may follow a graph block (lenient).
                self.skip_ws();
                if self.peek() == Some('.') {
                    self.bump();
                }
                return Ok(true);
            }
            self.parse_block_statement()?;
            return Ok(true);
        }
        match self.peek() {
            Some('@') => self.parse_directive()?,
            Some(_) if self.keyword_ahead("PREFIX", char::is_whitespace) => {
                self.parse_sparql_directive("PREFIX")?
            }
            Some(_) if self.keyword_ahead("BASE", |c| c.is_whitespace() || c == '<') => {
                self.parse_sparql_directive("BASE")?
            }
            Some('{') if self.trig => {
                self.bump();
                self.in_block = true;
                self.graph = None;
            }
            Some(_)
                if self.trig && self.keyword_ahead("GRAPH", |c| c.is_whitespace() || c == '<') =>
            {
                for _ in 0..5 {
                    self.bump();
                }
                self.skip_ws();
                let label = self.parse_graph_label()?;
                self.skip_ws();
                self.expect('{')?;
                self.in_block = true;
                self.graph = Some(label);
            }
            _ => self.parse_triples_statement()?,
        }
        Ok(true)
    }

    /// A graph label after `GRAPH`: an IRI, prefixed name, blank node or `[]`.
    fn parse_graph_label(&mut self) -> Result<Term> {
        if self.peek() == Some('[') {
            self.bump();
            self.skip_ws();
            self.expect(']')?;
            return Ok(self.fresh_blank());
        }
        match self.parse_term(true)? {
            t @ (Term::Iri(_) | Term::Blank(_)) => Ok(t),
            other => Err(self.err(format!("invalid graph label {other}"))),
        }
    }

    fn parse_directive(&mut self) -> Result<()> {
        self.bump(); // '@'
        let kw = self.read_bareword()?;
        match kw.as_str() {
            "prefix" => {
                self.skip_ws();
                let ns = self.read_prefix_ns()?;
                self.skip_ws();
                let iri = self.parse_iriref()?;
                self.expect_dot()?;
                self.prefixes.insert(ns, iri);
            }
            "base" => {
                self.skip_ws();
                let iri = self.parse_iriref()?;
                self.expect_dot()?;
                self.base = Some(iri);
            }
            other => return Err(self.err(format!("unknown directive '@{other}'"))),
        }
        Ok(())
    }

    fn parse_sparql_directive(&mut self, kw: &str) -> Result<()> {
        for _ in 0..kw.len() {
            self.bump();
        }
        if kw == "PREFIX" {
            self.skip_ws();
            let ns = self.read_prefix_ns()?;
            self.skip_ws();
            let iri = self.parse_iriref()?;
            self.prefixes.insert(ns, iri);
        } else {
            self.skip_ws();
            let iri = self.parse_iriref()?;
            self.base = Some(iri);
        }
        Ok(())
    }

    /// Read a prefix namespace token `p:` or `:`, returning the prefix (no
    /// colon). A prefix the names of the document could not use afterwards
    /// is refused: one ending in `.` (PN_PREFIX) or holding a term
    /// separator. Inner dots are fine (`ex.v2:`; review parser#11).
    fn read_prefix_ns(&mut self) -> Result<String> {
        let mut ns = String::new();
        while let Some(c) = self.peek() {
            if c == ':' {
                if ns.ends_with('.')
                    || ns.starts_with('.')
                    || ns.chars().any(is_term_separator_not_dot)
                {
                    return Err(self.err(format!(
                        "invalid prefix name '{ns}:' (a prefix cannot start or end with '.' or \
                         hold any of ;,()[]{{}}<\"')"
                    )));
                }
                self.bump();
                return Ok(ns);
            } else if c.is_whitespace() {
                break;
            } else {
                self.check_token(ns.len(), "a prefix name")?;
                ns.push(c);
                self.bump();
            }
        }
        Err(self.err("expected ':' in prefix declaration"))
    }

    /// A top-level statement. In TriG, a subject followed by `{` is a graph
    /// block's label instead.
    fn parse_triples_statement(&mut self) -> Result<()> {
        self.skip_ws();
        // A `[ … ]` blank-node property list subject already emits its own
        // triples, so the outer predicate-object list is optional (`[ :p :o ] .`
        // is a complete statement). A collection subject `( … )` is NOT — the
        // grammar still requires a predicate-object list after it.
        let subject_is_blank_list = self.peek() == Some('[');
        let subject = self.parse_term(false)?;
        self.ctx[0] = Some(subject.clone());
        self.skip_ws();
        if self.trig && self.peek() == Some('{') {
            if !matches!(subject, Term::Iri(_) | Term::Blank(_)) || !self.out.is_empty() {
                return Err(self.err(format!("invalid graph label {subject}")));
            }
            self.bump();
            self.in_block = true;
            self.graph = Some(subject);
            return Ok(());
        }
        if subject_is_blank_list && self.peek() == Some('.') {
            self.expect_dot()?;
            return Ok(());
        }
        self.parse_predicate_object_list(&subject)?;
        self.expect_dot()
    }

    /// A statement inside a TriG block: its final `.` may be omitted before
    /// the closing `}`.
    fn parse_block_statement(&mut self) -> Result<()> {
        let subject_is_blank_list = self.peek() == Some('[');
        let subject = self.parse_term(false)?;
        self.ctx[0] = Some(subject.clone());
        self.skip_ws();
        let standalone = subject_is_blank_list && matches!(self.peek(), Some('.') | Some('}'));
        if !standalone {
            self.parse_predicate_object_list(&subject)?;
            self.skip_ws();
        }
        match self.peek() {
            Some('.') => {
                self.no_number_after_dot()?;
                self.bump();
                Ok(())
            }
            Some('}') => Ok(()),
            other => Err(self.err(format!("expected '.' or '}}', found {other:?}"))),
        }
    }

    fn parse_predicate_object_list(&mut self, subject: &Term) -> Result<()> {
        loop {
            self.skip_ws();
            let predicate = self.parse_verb()?;
            self.ctx[1] = Some(predicate.clone());
            // object list
            loop {
                let object = self.parse_term(false)?;
                self.ctx[2] = Some(object.clone());
                self.emit(subject.clone(), predicate.clone(), object)?;
                self.skip_ws();
                if self.peek() == Some(',') {
                    self.bump();
                    continue;
                }
                break;
            }
            self.skip_ws();
            if self.peek() == Some(';') {
                self.bump();
                self.skip_ws();
                // trailing ';' before '.' (or `]` / `}`) is allowed
                if matches!(self.peek(), Some('.') | Some(']') | Some('}') | None) {
                    break;
                }
                // `; ;` repeated separators are allowed too
                while self.peek() == Some(';') {
                    self.bump();
                    self.skip_ws();
                }
                if matches!(self.peek(), Some('.') | Some(']') | Some('}') | None) {
                    break;
                }
                continue;
            }
            break;
        }
        Ok(())
    }

    fn parse_verb(&mut self) -> Result<Term> {
        self.skip_ws();
        // 'a' keyword (must be standalone)
        if self.peek() == Some('a')
            && self
                .peek2()
                .is_none_or(|c| c.is_whitespace() || matches!(c, '<' | '[' | '(' | '"'))
        {
            self.bump();
            return Ok(Term::iri(RDF_TYPE));
        }
        self.parse_term(true)
    }

    /// Parse a term. `verb_pos` is true when parsing a predicate (no literals).
    fn parse_term(&mut self, verb_pos: bool) -> Result<Term> {
        self.skip_ws();
        // Every `[ … ]` / `( … )` nesting level enters through exactly one
        // `parse_term`, so bounding depth here bounds the whole recursion. On the
        // error path the count is not restored, but that only aborts the
        // statement (the driver resets it); the success path below decrements
        // so sibling terms are unaffected.
        self.depth += 1;
        if self.depth > MAX_NESTING_DEPTH {
            return Err(self.err("blank-node / collection nesting too deep"));
        }
        let out = match self.peek() {
            Some('<') => Ok(Term::Iri(self.parse_iriref()?)),
            Some('"') | Some('\'') if !verb_pos => self.parse_literal(),
            Some('[') if !verb_pos => self.parse_blank_node_property_list(),
            Some('(') if !verb_pos => self.parse_collection(),
            Some('_') if self.peek2() == Some(':') => self.parse_blank(),
            Some(c) if (c.is_ascii_digit() || c == '+' || c == '-' || c == '.') && !verb_pos => {
                self.parse_numeric()
            }
            Some(_) => self.parse_prefixed_or_keyword(verb_pos),
            None => Err(self.err("expected a term, found end of input")),
        };
        self.depth -= 1;
        out
    }

    /// `[ predicateObjectList? ]` — a fresh blank node carrying the listed
    /// properties. Returns the blank node so it can fill the enclosing position.
    fn parse_blank_node_property_list(&mut self) -> Result<Term> {
        self.expect('[')?;
        let node = self.fresh_blank();
        self.skip_ws();
        if self.peek() == Some(']') {
            self.bump(); // empty `[]` is just an anonymous blank node
            return Ok(node);
        }
        self.parse_predicate_object_list(&node)?;
        self.skip_ws();
        self.expect(']')?;
        Ok(node)
    }

    /// `( item* )` — an RDF collection, lowered to an `rdf:first`/`rdf:rest`
    /// chain terminated by `rdf:nil`. Returns the chain head (`rdf:nil` if empty).
    fn parse_collection(&mut self) -> Result<Term> {
        self.expect('(')?;
        let nil = Term::iri(format!("{RDF_NS}nil"));
        let mut items = Vec::new();
        loop {
            self.skip_ws();
            match self.peek() {
                Some(')') => {
                    self.bump();
                    break;
                }
                None => return Err(self.err("unterminated collection '('")),
                _ => {
                    let item = self.parse_term(false)?;
                    self.charge(item.heap_bytes())?;
                    items.push(item);
                }
            }
        }
        if items.is_empty() {
            return Ok(nil);
        }
        let first = Term::iri(format!("{RDF_NS}first"));
        let rest = Term::iri(format!("{RDF_NS}rest"));
        let head = self.fresh_blank();
        let mut current = head.clone();
        let n = items.len();
        for (i, item) in items.into_iter().enumerate() {
            self.emit(current.clone(), first.clone(), item)?;
            let next = if i + 1 < n {
                self.fresh_blank()
            } else {
                nil.clone()
            };
            self.emit(current.clone(), rest.clone(), next.clone())?;
            current = next;
        }
        Ok(head)
    }

    fn parse_iriref(&mut self) -> Result<String> {
        self.expect('<')?;
        let mut s = String::new();
        loop {
            // IRIREF excludes spaces and control characters (upstream's lexer
            // also stops at a space). Not consuming it keeps a tolerant
            // import's resync on this line: `<oops .` must not swallow the
            // statements after it while looking for a '>'.
            if matches!(self.peek(), Some(c) if c <= ' ') {
                return Err(self.err("invalid IRI (space or control character before '>')"));
            }
            if let Err(e) = self.check_token(s.len(), "an IRI") {
                // Stop after the IRI, not inside it (see `resync`).
                self.skip_rest_of_iri();
                return Err(e);
            }
            match self.bump() {
                Some('>') => return Ok(self.resolve_iri(&s)),
                Some('\\') => {
                    // \uXXXX / \UXXXXXXXX
                    let escaped = match self.peek() {
                        Some('u') => {
                            self.bump();
                            self.read_hex(&mut s, 4)
                        }
                        Some('U') => {
                            self.bump();
                            self.read_hex(&mut s, 8)
                        }
                        other => Err(self.err(format!("invalid IRI escape '\\{other:?}'"))),
                    };
                    if let Err(e) = escaped {
                        // Stop after the IRI, not inside it (see `resync`).
                        self.skip_rest_of_iri();
                        return Err(e);
                    }
                }
                Some(c) => s.push(c),
                None => return Err(self.err("unterminated IRI")),
            }
        }
    }

    /// After an error inside an IRI: move past its `>` (or to the space or
    /// control character that ends it), without holding it.
    fn skip_rest_of_iri(&mut self) {
        while let Some(c) = self.peek() {
            if c <= ' ' {
                break;
            }
            self.bump();
            if c == '>' {
                break;
            }
        }
    }

    fn parse_blank(&mut self) -> Result<Term> {
        self.expect('_')?;
        self.expect(':')?;
        let mut label = String::new();
        while let Some(c) = self.peek() {
            if c == '.' {
                // A label never ends with '.' (BLANK_NODE_LABEL): the dots
                // are part of it only if a label character follows them —
                // `_:b.}` / `_:b.# note` / `_:b.<s2> …` end the statement.
                let dots = (0..MAX_LOOKAHEAD - 1)
                    .take_while(|&k| self.src.peek_at(k) == Some('.'))
                    .count();
                if !self.src.peek_at(dots).is_some_and(is_blank_label_char) {
                    break;
                }
                for _ in 0..dots {
                    label.push('.');
                    self.bump();
                }
            } else if is_blank_label_char(c) {
                self.check_token(label.len(), "a blank node label")?;
                label.push(c);
                self.bump();
            } else {
                break;
            }
        }
        if label.is_empty() {
            return Err(self.err("empty blank node label"));
        }
        Ok(Term::Blank(self.labels.explicit(&label)))
    }

    fn parse_prefixed_or_keyword(&mut self, verb_pos: bool) -> Result<Term> {
        // Could be `prefix:local`, `:local`, or a boolean literal.
        let mut prefix = String::new();
        while let Some(c) = self.peek() {
            if c == '.' {
                // PN_PREFIX may hold '.', not at its end: the dots belong
                // to the prefix when a prefix character follows them
                // (`ex.v2:a`; review parser#11), else they end the
                // statement (`true.`).
                let dots = (0..MAX_LOOKAHEAD - 1)
                    .take_while(|&k| self.src.peek_at(k) == Some('.'))
                    .count();
                if prefix.is_empty() || !self.src.peek_at(dots).is_some_and(is_prefix_char) {
                    break;
                }
                for _ in 0..dots {
                    prefix.push('.');
                    self.bump();
                }
                continue;
            }
            // Stop at the ':' that ends the prefix, or any term separator.
            if c == ':' || c.is_whitespace() || is_term_separator(c) {
                break;
            }
            self.check_token(prefix.len(), "a prefixed name")?;
            prefix.push(c);
            self.bump();
        }
        if self.peek() == Some(':') {
            self.bump();
            let local = self.read_pn_local()?;
            let ns = self
                .prefixes
                .get(&prefix)
                .ok_or_else(|| self.err(format!("undefined prefix '{prefix}:'")))?;
            return Ok(Term::Iri(format!("{ns}{local}")));
        }
        // Not a prefixed name: maybe a boolean literal in object position.
        if !verb_pos && (prefix == "true" || prefix == "false") {
            return Ok(Term::typed_literal(prefix, xsd::BOOLEAN));
        }
        let found = prefix.chars().next().or_else(|| self.peek()).unwrap_or(' ');
        Err(self.err(format!("expected a prefixed name or IRI, found '{found}'")))
    }

    /// The local part of a prefixed name (lenient, see the module docs).
    fn read_pn_local(&mut self) -> Result<String> {
        let mut local = String::new();
        while let Some(c) = self.peek() {
            self.check_token(local.len(), "a prefixed name")?;
            if c == '\\' {
                match self.peek2() {
                    Some(e) if LOCAL_ESCAPES.contains(e) => {
                        self.bump();
                        self.bump();
                        local.push(e);
                    }
                    _ => return Err(self.err("invalid escape in prefixed name")),
                }
            } else if c == '.' {
                // A '.' is part of the local name only if a name char follows.
                if self.peek2().is_some_and(is_std_local_char) {
                    local.push('.');
                    self.bump();
                } else {
                    break;
                }
            } else if is_lenient_local_char(c) {
                local.push(c);
                self.bump();
            } else {
                break;
            }
        }
        Ok(local)
    }

    fn parse_literal(&mut self) -> Result<Term> {
        let quote = self.bump().unwrap(); // " or '
        let triple = self.peek() == Some(quote) && self.peek2() == Some(quote);
        if triple {
            self.bump();
            self.bump();
        }
        let mut value = String::new();
        loop {
            if let Err(e) = self.check_token(value.len(), "a string literal") {
                self.skip_rest_of_literal(quote, triple);
                return Err(e);
            }
            match self.peek() {
                None => return Err(self.err("unterminated literal")),
                // A raw line break in a short string: W3C Turtle forbids it
                // (STRING_LITERAL_QUOTE), upstream's lexer (`lexString`)
                // reads it into the value, and so does this reader — while
                // recording from here, so that a statement that then fails
                // (a closing quote was missing, most likely) is read again
                // from this line break instead of swallowing the lines
                // after it (see `CharSource::record_from`).
                Some(c @ ('\n' | '\r')) if !triple => {
                    let line = self.src.line();
                    self.src.record_from(line);
                    value.push(c);
                    self.bump();
                }
                Some('\\') => {
                    self.bump();
                    if let Err(e) = self.read_string_escape(&mut value) {
                        self.skip_rest_of_literal(quote, triple);
                        return Err(e);
                    }
                }
                Some(c) if c == quote => {
                    if triple {
                        if self.peek2() == Some(quote) && self.src.peek_at(2) == Some(quote) {
                            self.bump();
                            self.bump();
                            self.bump();
                            break;
                        }
                        value.push(c);
                        self.bump();
                    } else {
                        self.bump();
                        self.src.end_literal();
                        break;
                    }
                }
                Some(c) => {
                    value.push(c);
                    self.bump();
                }
            }
        }
        // optional @lang or ^^datatype
        match self.peek() {
            Some('@') => {
                self.bump();
                let mut lang = String::new();
                while let Some(c) = self.peek() {
                    if c.is_ascii_alphanumeric() || c == '-' {
                        self.check_token(lang.len(), "a language tag")?;
                        lang.push(c);
                        self.bump();
                    } else {
                        break;
                    }
                }
                // LANGTAG needs a letter (as the N-Triples reader, and the
                // dictionary's readers, require).
                if lang.is_empty() {
                    return Err(self.err("empty language tag after '@'"));
                }
                // The shared LANGTAG rule of every reader (review parser#1).
                if !crate::model::term::is_valid_lang_tag(&lang) {
                    return Err(self.err(format!("invalid language tag '@{lang}'")));
                }
                Ok(Term::Literal {
                    value,
                    datatype: None,
                    lang: Some(lang),
                })
            }
            Some('^') if self.peek2() == Some('^') => {
                self.bump();
                self.bump();
                let dt = match self.parse_term(true)? {
                    Term::Iri(iri) => iri,
                    other => {
                        return Err(self.err(format!("datatype must be an IRI, got {other:?}")))
                    }
                };
                Ok(Term::Literal {
                    value,
                    datatype: Some(dt),
                    lang: None,
                })
            }
            _ => Ok(Term::Literal {
                value,
                datatype: None,
                lang: None,
            }),
        }
    }

    /// After a bad escape: move past the literal's closing quote(s), so that
    /// a failed statement leaves the parser outside the string (`resync`
    /// relies on it). A short string still stops before a line break.
    fn skip_rest_of_literal(&mut self, quote: char, triple: bool) {
        while let Some(c) = self.peek() {
            match c {
                '\n' | '\r' if !triple => return,
                '\\' => {
                    self.bump();
                    if triple || !matches!(self.peek(), Some('\n' | '\r')) {
                        self.bump();
                    }
                }
                c if c == quote => {
                    if !triple {
                        self.bump();
                        return;
                    }
                    if self.peek2() == Some(quote) && self.src.peek_at(2) == Some(quote) {
                        self.bump();
                        self.bump();
                        self.bump();
                        return;
                    }
                    self.bump();
                }
                _ => {
                    self.bump();
                }
            }
        }
    }

    /// A numeric literal, lexed as the Turtle grammar's longest match of
    /// (§6.5):
    ///
    /// ```text
    /// INTEGER  ::= [+-]? [0-9]+
    /// DECIMAL  ::= [+-]? [0-9]* '.' [0-9]+
    /// DOUBLE   ::= [+-]? ([0-9]+ '.' [0-9]* EXPONENT | '.' [0-9]+ EXPONENT | [0-9]+ EXPONENT)
    /// EXPONENT ::= [eE] [+-]? [0-9]+
    /// ```
    ///
    /// What follows the number is left to the statement: `1e` is the
    /// integer `1` followed by `e` (an error there), `1.5.5` the decimal
    /// `1.5` followed by the decimal `.5` (see [`Parser::expect_dot`]), and
    /// `1.e5` a double (review parser#10: `1e`, `1E+`, `1.5.5` and `1e5e5`
    /// were stored as numbers, and `1.e5` was refused).
    fn parse_numeric(&mut self) -> Result<Term> {
        let mut s = String::new();
        if matches!(self.peek(), Some('+') | Some('-')) {
            s.push(self.bump().unwrap());
        }
        let int_digits = self.read_digits(&mut s)?;
        let mut fraction = false;
        if self.peek() == Some('.') {
            if self.peek2().is_some_and(|c| c.is_ascii_digit()) {
                // '.' [0-9]+ (DECIMAL, or a DOUBLE's mantissa).
                s.push('.');
                self.bump();
                self.read_digits(&mut s)?;
                fraction = true;
            } else if int_digits > 0 && self.exponent_at(1) {
                // [0-9]+ '.' EXPONENT: `1.e5`.
                s.push('.');
                self.bump();
            }
        }
        if int_digits == 0 && !fraction {
            return Err(self.err("invalid numeric literal"));
        }
        let mut double = false;
        if self.exponent_at(0) {
            s.push(self.bump().unwrap()); // e / E
            if matches!(self.peek(), Some('+') | Some('-')) {
                s.push(self.bump().unwrap());
            }
            self.read_digits(&mut s)?;
            double = true;
        }
        let dt = if double {
            xsd::DOUBLE
        } else if fraction {
            xsd::DECIMAL
        } else {
            xsd::INTEGER
        };
        Ok(Term::typed_literal(s, dt))
    }

    /// Append the run of ASCII digits that follows to `s`; how many.
    fn read_digits(&mut self, s: &mut String) -> Result<usize> {
        let mut n = 0;
        while let Some(c) = self.peek().filter(char::is_ascii_digit) {
            self.check_token(s.len(), "a number")?;
            s.push(c);
            self.bump();
            n += 1;
        }
        Ok(n)
    }

    /// Whether an EXPONENT (`[eE] [+-]? [0-9]+`) starts `k` characters ahead.
    fn exponent_at(&mut self, k: usize) -> bool {
        if !matches!(self.src.peek_at(k), Some('e' | 'E')) {
            return false;
        }
        let digit = if matches!(self.src.peek_at(k + 1), Some('+' | '-')) {
            k + 2
        } else {
            k + 1
        };
        self.src.peek_at(digit).is_some_and(|c| c.is_ascii_digit())
    }

    fn read_string_escape(&mut self, out: &mut String) -> Result<()> {
        if matches!(self.peek(), Some('\n' | '\r')) {
            return Err(self.err("invalid escape: '\\' at the end of a line"));
        }
        match self.bump() {
            Some('t') => out.push('\t'),
            Some('n') => out.push('\n'),
            Some('r') => out.push('\r'),
            Some('b') => out.push('\u{0008}'),
            Some('f') => out.push('\u{000C}'),
            Some('"') => out.push('"'),
            Some('\'') => out.push('\''),
            Some('\\') => out.push('\\'),
            Some('u') => self.read_hex(out, 4)?,
            Some('U') => self.read_hex(out, 8)?,
            Some(c) => return Err(self.err(format!("invalid escape '\\{c}'"))),
            None => return Err(self.err("dangling backslash")),
        }
        Ok(())
    }

    fn read_hex(&mut self, out: &mut String, n: usize) -> Result<()> {
        let mut code = 0u32;
        for _ in 0..n {
            // Peeked, not consumed: a bad digit may be a closing quote.
            let c = self
                .peek()
                .ok_or_else(|| self.err("truncated \\u escape"))?;
            let d = c
                .to_digit(16)
                .ok_or_else(|| self.err(format!("bad hex digit '{c}'")))?;
            self.bump();
            code = code * 16 + d;
        }
        out.push(char::from_u32(code).ok_or_else(|| self.err("invalid code point"))?);
        Ok(())
    }

    fn read_bareword(&mut self) -> Result<String> {
        let mut w = String::new();
        while let Some(c) = self.peek() {
            if c.is_ascii_alphabetic() {
                self.check_token(w.len(), "a directive name")?;
                w.push(c);
                self.bump();
            } else {
                break;
            }
        }
        Ok(w)
    }

    fn expect(&mut self, c: char) -> Result<()> {
        if self.peek() == Some(c) {
            self.bump();
            Ok(())
        } else {
            let found = self.peek();
            Err(self.err(format!("expected '{c}', found {found:?}")))
        }
    }

    /// The `.` that ends a statement or directive. A `.` followed by a
    /// digit is never one: it starts a DECIMAL / DOUBLE (`<s> <p> 1.5.5 .`
    /// is the number `1.5` followed by the number `.5`, a syntax error; it
    /// was read as `1.5`, then a stray statement `5 .`).
    fn expect_dot(&mut self) -> Result<()> {
        self.skip_ws();
        self.no_number_after_dot()?;
        self.expect('.')
    }

    /// `Err` when the next characters are `.` and a digit (a number, not a
    /// statement terminator).
    fn no_number_after_dot(&mut self) -> Result<()> {
        if self.peek() == Some('.') && self.peek2().is_some_and(|c| c.is_ascii_digit()) {
            return Err(
                self.err("expected '.', found a number starting with '.' (malformed number?)")
            );
        }
        Ok(())
    }

    /// Resolve a relative IRI against the `@base` / `BASE` in force (the
    /// shared RFC 3986 resolver of every reader, [`crate::parser::iri`]).
    fn resolve_iri(&self, s: &str) -> String {
        match &self.base {
            Some(base) => crate::parser::iri::resolve(base, s),
            None => s.to_string(),
        }
    }
}

/// The error of a statement replayed from the first raw line break of one
/// of its short string literals (opened on `line`): reported on that line,
/// the literal's closing quote being the likely culprit.
fn literal_span_error(e: &GStoreError, line: usize, overflow: bool) -> GStoreError {
    let detail = if overflow {
        format!(
            "a string literal runs across line breaks for more than {} KiB",
            crate::parser::stream::MAX_LITERAL_SPAN / 1024
        )
    } else {
        match e {
            GStoreError::RdfParse { msg, .. } => msg.clone(),
            other => other.to_string(),
        }
    };
    GStoreError::RdfParse {
        line,
        msg: format!(
            "{detail} (a string literal opened on this line runs across a line break: is its \
             closing quote missing?)"
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_prefix_directive_and_prefixed_names() {
        let doc = "\
@prefix rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> .
@prefix ub: <http://ex/ub#> .
<http://ex/u0> rdf:type ub:University .
<http://ex/u0> ub:name \"University0\" .
";
        let ts = parse_str(doc).unwrap();
        assert_eq!(ts.len(), 2);
        assert_eq!(ts[0].predicate, Term::iri(RDF_TYPE));
        assert_eq!(ts[0].object, Term::iri("http://ex/ub#University"));
        assert_eq!(ts[1].object, Term::plain_literal("University0"));
    }

    #[test]
    fn keyword_a_is_rdf_type() {
        let doc = "@prefix : <http://e/> . :x a :T .";
        let ts = parse_str(doc).unwrap();
        assert_eq!(ts[0].predicate, Term::iri(RDF_TYPE));
        assert_eq!(ts[0].subject, Term::iri("http://e/x"));
        assert_eq!(ts[0].object, Term::iri("http://e/T"));
    }

    #[test]
    fn predicate_object_and_object_lists() {
        let doc = "@prefix : <http://e/> . :s :p :a , :b ; :q :c .";
        let ts = parse_str(doc).unwrap();
        assert_eq!(ts.len(), 3);
        assert_eq!(ts[0].object, Term::iri("http://e/a"));
        assert_eq!(ts[1].object, Term::iri("http://e/b"));
        assert_eq!(ts[2].predicate, Term::iri("http://e/q"));
    }

    #[test]
    fn ntriples_is_valid_turtle() {
        // tab-separated full IRIs + literal — the gStore small.nt shape.
        let doc = "<root>\t<name>\t\"Bookug Lobert\"\t.\n<root>\t<contain>\t<node0>\t.";
        let ts = parse_str(doc).unwrap();
        assert_eq!(ts.len(), 2);
        assert_eq!(ts[0].subject, Term::iri("root"));
        assert_eq!(ts[0].object, Term::plain_literal("Bookug Lobert"));
    }

    #[test]
    fn typed_and_numeric_literals() {
        let doc = "@prefix xsd: <http://www.w3.org/2001/XMLSchema#> . <a> <salary> \"2500\"^^xsd:integer . <a> <age> 42 . <a> <h> 1.5 .";
        let ts = parse_str(doc).unwrap();
        assert_eq!(ts[0].object, Term::typed_literal("2500", xsd::INTEGER));
        assert_eq!(ts[1].object, Term::typed_literal("42", xsd::INTEGER));
        assert_eq!(ts[2].object, Term::typed_literal("1.5", xsd::DECIMAL));
    }

    #[test]
    fn base_resolves_relative_iris() {
        let doc = "@base <http://ex/> . <a> <p> <b> .";
        let ts = parse_str(doc).unwrap();
        assert_eq!(ts[0].subject, Term::iri("http://ex/a"));
        assert_eq!(ts[0].object, Term::iri("http://ex/b"));
    }

    #[test]
    fn sparql_style_prefix_without_at() {
        let doc = "PREFIX : <http://e/>\n:s :p :o .";
        let ts = parse_str(doc).unwrap();
        assert_eq!(ts[0].subject, Term::iri("http://e/s"));
    }

    #[test]
    fn lang_literal() {
        let doc = "<a> <b> \"chat\"@fr .";
        let ts = parse_str(doc).unwrap();
        assert_eq!(
            ts[0].object,
            Term::Literal {
                value: "chat".into(),
                datatype: None,
                lang: Some("fr".into())
            }
        );
    }

    #[test]
    fn undefined_prefix_errors() {
        let e = parse_str("<a> <b> ub:Thing .").unwrap_err();
        assert!(matches!(e, GStoreError::RdfParse { .. }));
    }

    #[test]
    fn comments_and_blank_lines() {
        let doc = "# header\n\n@prefix : <http://e/> .\n# mid\n:s :p :o .\n";
        let ts = parse_str(doc).unwrap();
        assert_eq!(ts.len(), 1);
    }

    #[test]
    fn blank_node_property_list_as_object() {
        let doc = "@prefix : <http://e/> . :s :p [ :q :r ; :u :v ] .";
        let ts = parse_str(doc).unwrap();
        // (B :q :r), (B :u :v), (:s :p B)
        assert_eq!(ts.len(), 3);
        let outer = ts
            .iter()
            .find(|t| t.predicate == Term::iri("http://e/p"))
            .unwrap();
        let b = match &outer.object {
            Term::Blank(l) => l.clone(),
            other => panic!("expected blank object, got {other:?}"),
        };
        // the blank node carries both inner properties
        assert_eq!(
            ts.iter()
                .filter(|t| matches!(&t.subject, Term::Blank(l) if l == &b))
                .count(),
            2
        );
    }

    #[test]
    fn blank_node_property_list_as_subject_standalone() {
        let doc = "@prefix : <http://e/> . [ :p :o ; :q :r ] .";
        let ts = parse_str(doc).unwrap();
        assert_eq!(ts.len(), 2);
        // both share one blank subject
        match (&ts[0].subject, &ts[1].subject) {
            (Term::Blank(a), Term::Blank(b)) => assert_eq!(a, b),
            other => panic!("expected blank subjects, got {other:?}"),
        }
    }

    #[test]
    fn empty_blank_node_is_anonymous() {
        let doc = "@prefix : <http://e/> . :s :p [] .";
        let ts = parse_str(doc).unwrap();
        assert_eq!(ts.len(), 1);
        assert!(matches!(ts[0].object, Term::Blank(_)));
    }

    #[test]
    fn collection_lowers_to_rdf_list() {
        let doc = "@prefix : <http://e/> . :s :p ( :a :b :c ) .";
        let ts = parse_str(doc).unwrap();
        // 3 first + 3 rest + 1 outer = 7 triples
        assert_eq!(ts.len(), 7);
        let first = Term::iri(format!("{RDF_NS}first"));
        let rest = Term::iri(format!("{RDF_NS}rest"));
        let nil = Term::iri(format!("{RDF_NS}nil"));
        assert_eq!(ts.iter().filter(|t| t.predicate == first).count(), 3);
        assert_eq!(ts.iter().filter(|t| t.predicate == rest).count(), 3);
        assert!(ts.iter().any(|t| t.object == nil));
        // the items appear in order as rdf:first objects
        let firsts: Vec<&Term> = ts
            .iter()
            .filter(|t| t.predicate == first)
            .map(|t| &t.object)
            .collect();
        assert!(firsts.contains(&&Term::iri("http://e/a")));
        assert!(firsts.contains(&&Term::iri("http://e/c")));
    }

    #[test]
    fn empty_collection_is_nil() {
        let doc = "@prefix : <http://e/> . :s :p () .";
        let ts = parse_str(doc).unwrap();
        assert_eq!(ts.len(), 1);
        assert_eq!(ts[0].object, Term::iri(format!("{RDF_NS}nil")));
    }

    #[test]
    fn deeply_nested_collection_errors_instead_of_overflowing() {
        // Far more nesting than MAX_NESTING_DEPTH: must return an error rather
        // than recurse until the stack overflows and aborts the process.
        let doc = format!(
            "@prefix : <http://e/> .\n:s :p {}{}",
            "(".repeat(400),
            ")".repeat(400)
        );
        assert!(
            parse_str(&doc).is_err(),
            "pathologically deep nesting must be rejected"
        );
    }

    #[test]
    fn nested_blank_and_collection() {
        let doc = "@prefix : <http://e/> . :s :p [ :q ( :a :b ) ] .";
        let ts = parse_str(doc).unwrap();
        // inner: 2 first + 2 rest = 4 ; B :q head ; :s :p B  => 6
        assert_eq!(ts.len(), 6);
    }

    #[test]
    fn standalone_collection_subject_is_rejected() {
        // `( :a :b ) .` has no predicate-object list; only `[ … ]` may stand alone.
        let doc = "@prefix : <http://e/> . ( :a :b ) .";
        assert!(parse_str(doc).is_err());
    }

    #[test]
    fn minted_blank_cannot_collide_with_explicit() {
        // An explicit `_:g` blank and a minted one must stay distinct.
        let doc = "@prefix : <http://e/> . _:g :p [ :q :r ] .";
        let ts = parse_str(doc).unwrap();
        // _:g :p B  and  B :q :r  → two distinct blank subjects
        let blanks: std::collections::HashSet<String> = ts
            .iter()
            .filter_map(|t| match &t.subject {
                Term::Blank(l) => Some(l.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(blanks.len(), 2);
    }

    #[test]
    fn minted_labels_round_trip_through_parse_term() {
        let ts = parse_str("@prefix : <http://e/> . :s :p [ :q ( :a ) ] .").unwrap();
        for t in &ts {
            for term in [&t.subject, &t.object] {
                if let Term::Blank(_) = term {
                    let back = crate::parser::ntriples::parse_term(&term.to_string()).unwrap();
                    assert_eq!(&back, term);
                }
            }
        }
    }

    #[test]
    fn lenient_local_names_like_upstream() {
        let doc = "@prefix ex: <http://e/> .\n\
                   ex:a/b ex:page#top ex:q?x=1&y=2 .\n\
                   ex:a:b ex:p ex:c\\,d .\n\
                   ex:s ex:p ex:o . # a comment after whitespace\n\
                   ex:t ex:p ex:o .# a comment after the dot\n";
        let ts = parse_str(doc).unwrap();
        assert_eq!(ts.len(), 4);
        assert_eq!(ts[0].subject, Term::iri("http://e/a/b"));
        assert_eq!(ts[0].predicate, Term::iri("http://e/page#top"));
        assert_eq!(ts[0].object, Term::iri("http://e/q?x=1&y=2"));
        assert_eq!(ts[1].subject, Term::iri("http://e/a:b"));
        assert_eq!(ts[1].object, Term::iri("http://e/c,d"));
        assert_eq!(ts[3].object, Term::iri("http://e/o"));
    }

    /// A tolerant sink: collects statements and errors.
    #[derive(Default)]
    struct Tolerant {
        quads: Vec<Quad>,
        errors: Vec<SyntaxError>,
    }

    impl StatementSink for Tolerant {
        fn statement(&mut self, quads: &mut Vec<Quad>) -> Result<()> {
            self.quads.append(quads);
            Ok(())
        }
        fn error(&mut self, err: SyntaxError) -> Result<()> {
            self.errors.push(err);
            Ok(())
        }
    }

    #[test]
    fn tolerant_parse_skips_the_bad_statement_and_resyncs_at_the_next_line() {
        let doc = "@prefix : <http://e/> .\n\
                   :a :p :o1 .\n\
                   :b :p undefined:x .\n\
                   :c :p :o2 ; :q :o3 :extra .\n\
                   :d :p :o3 .\n\
                   \"lit\" :p :o4 .\n\
                   :e :p \"bad \\q escape\" .\n\
                   :f :p :o5 .\n";
        let mut sink = Tolerant::default();
        parse_reader(doc.as_bytes(), BlankLabeler::keep(), &mut sink).unwrap();
        let subjects: Vec<String> = sink.quads.iter().map(|q| q.subject.to_string()).collect();
        // `:c`'s statement is dropped whole (no partial `:c :p :o2`); the
        // literal subject is the import layer's business, not a syntax error.
        assert_eq!(
            subjects,
            ["<http://e/a>", "<http://e/d>", "\"lit\"", "<http://e/f>"]
        );
        let lines: Vec<usize> = sink.errors.iter().map(|e| e.line).collect();
        assert_eq!(lines, [3, 4, 7], "{:?}", sink.errors);
        assert!(sink.errors[0].message.contains("undefined prefix"));
        assert!(sink.errors[0].context.contains("<http://e/b>"));
        // A strict parse of the same document stops at line 3.
        let err = parse_str(doc).unwrap_err();
        assert!(
            matches!(err, GStoreError::RdfParse { line: 3, .. }),
            "{err}"
        );
    }

    #[test]
    fn an_error_found_on_a_later_line_skips_that_line_like_upstream() {
        // The unterminated collection swallows the next line's terms; the
        // error surfaces on line 3, whose rest is discarded (upstream's
        // `discardLine` does the same), so `:d` is lost and `:e` is kept.
        let doc = "@prefix : <http://e/> .\n\
                   :c :p ( :unterminated\n\
                   :d :p :o3 .\n\
                   :e :p :o4 .\n";
        let mut sink = Tolerant::default();
        parse_reader(doc.as_bytes(), BlankLabeler::keep(), &mut sink).unwrap();
        assert_eq!(sink.quads.len(), 1);
        assert_eq!(sink.quads[0].subject, Term::iri("http://e/e"));
        assert_eq!(sink.errors.len(), 1);
        assert_eq!(sink.errors[0].line, 3);
    }

    #[test]
    fn an_iri_stops_at_a_space_so_a_missing_gt_costs_one_line() {
        // Upstream's lexer ends an IRI at a space too ("invalid URI"); the
        // next line's statement survives a tolerant import.
        let doc = "@prefix : <http://e/> .\n\
                   :a :p <oops .\n\
                   :b :p :o .\n\
                   :c :p <http://e/x\ty> .\n\
                   :d :p :o .\n";
        let mut sink = Tolerant::default();
        parse_reader(doc.as_bytes(), BlankLabeler::keep(), &mut sink).unwrap();
        let subjects: Vec<String> = sink.quads.iter().map(|q| q.subject.to_string()).collect();
        assert_eq!(subjects, ["<http://e/b>", "<http://e/d>"]);
        let lines: Vec<usize> = sink.errors.iter().map(|e| e.line).collect();
        assert_eq!(lines, [2, 4], "{:?}", sink.errors);
        assert!(sink.errors[0].message.contains("invalid IRI"));
        assert!(parse_str("<http://e/a b> <http://e/p> <http://e/o> .").is_err());
        assert!(parse_str("<http://e/a%20b> <http://e/p> <http://e/o> .").is_ok());
    }

    #[test]
    fn tolerant_trig_recovery_stays_inside_the_block() {
        let doc = "@prefix : <http://e/> .\n\
                   :g {\n\
                   :a :p :o .\n\
                   :b :p ?bad .\n\
                   :c :p :o\n\
                   }\n\
                   :d :p :o .\n";
        let mut sink = Tolerant::default();
        parse_reader_trig(doc.as_bytes(), BlankLabeler::keep(), &mut sink).unwrap();
        let got: Vec<(String, Option<Term>)> = sink
            .quads
            .iter()
            .map(|q| (q.subject.to_string(), q.graph.clone()))
            .collect();
        let g = Some(Term::iri("http://e/g"));
        assert_eq!(
            got,
            [
                ("<http://e/a>".to_string(), g.clone()),
                ("<http://e/c>".to_string(), g),
                ("<http://e/d>".to_string(), None)
            ]
        );
        assert_eq!(sink.errors.len(), 1);
    }

    #[test]
    fn a_bad_statement_on_a_block_s_last_line_still_closes_the_block() {
        let doc = "@prefix : <http://e/> .\n\
                   :g { :a :p \"}\" . :bad :p }\n\
                   :d :p :o .\n\
                   :h { :x :p :y . :z :p ?q # } in a comment\n\
                   :w :p :v }\n\
                   :e :p :o .\n";
        let mut sink = Tolerant::default();
        parse_reader_trig(doc.as_bytes(), BlankLabeler::keep(), &mut sink).unwrap();
        let got: Vec<(String, Option<Term>)> = sink
            .quads
            .iter()
            .map(|q| (q.subject.to_string(), q.graph.clone()))
            .collect();
        let (g, h) = (Some(Term::iri("http://e/g")), Some(Term::iri("http://e/h")));
        assert_eq!(
            got,
            [
                ("<http://e/a>".to_string(), g),
                ("<http://e/d>".to_string(), None),
                ("<http://e/x>".to_string(), h.clone()),
                ("<http://e/w>".to_string(), h),
                ("<http://e/e>".to_string(), None),
            ]
        );
        assert_eq!(sink.errors.len(), 2);
    }

    /// `(subject, graph)` of each quad a tolerant TriG parse keeps, and its
    /// error count.
    fn tolerant_trig(doc: &str) -> (Vec<(String, Option<Term>)>, usize) {
        let mut sink = Tolerant::default();
        parse_reader_trig(doc.as_bytes(), BlankLabeler::keep(), &mut sink).unwrap();
        let got = sink
            .quads
            .iter()
            .map(|q| (q.subject.to_string(), q.graph.clone()))
            .collect();
        (got, sink.errors.len())
    }

    #[test]
    fn an_unterminated_short_literal_fails_only_its_line() {
        let mut doc = String::from("<s0> <p> <o0> .\n<s1> <p> \"unterminated .\n");
        for i in 0..100 {
            doc.push_str(&format!("<s{}> <p> <o> .\n", i + 2));
        }
        // An escaped closing quote, and a backslash ending the line.
        doc.push_str("<x> <p> \"C:\\\\dir\\\" .\n<y> <p> <o> .\n<z> <p> \"a\\\n<w> <p> <o> .\n");
        let mut sink = Tolerant::default();
        parse_reader(doc.as_bytes(), BlankLabeler::keep(), &mut sink).unwrap();
        assert_eq!(sink.quads.len(), 103, "{:?}", sink.errors);
        let lines: Vec<usize> = sink.errors.iter().map(|e| e.line).collect();
        assert_eq!(lines, [2, 103, 105], "{:?}", sink.errors);
        // Line 2's string ran on to line 103's quote, then the statement
        // failed: replayed from its line break, reported on its line.
        assert!(
            sink.errors[0].message.contains("closing quote missing"),
            "{:?}",
            sink.errors
        );
        // A long string may still span lines.
        let ts = parse_str("<s> <p> \"\"\"a\nb\"\"\" .").unwrap();
        assert_eq!(ts[0].object, Term::plain_literal("a\nb"));
    }

    #[test]
    fn short_strings_may_hold_raw_line_breaks_like_upstream() {
        // Upstream's `lexString` reads a raw line break into the value.
        let ts = parse_str("<s> <p> \"a\nb\" .\n<s> <q> 'c\r\nd'@en .\n<t> <p> <o> .\n").unwrap();
        assert_eq!(ts.len(), 3);
        assert_eq!(ts[0].object, Term::plain_literal("a\nb"));
        assert_eq!(
            ts[1].object,
            Term::Literal {
                value: "c\r\nd".into(),
                datatype: None,
                lang: Some("en".into())
            }
        );
        // Several lines, an escape and a predicate-object list after it.
        let doc = "<s> <p> \"line 1\nline \\\"2\\\"\n\nline 4\" ; <q> 1 .\n<u> <p> <o> .\n";
        let mut sink = Tolerant::default();
        parse_reader(doc.as_bytes(), BlankLabeler::keep(), &mut sink).unwrap();
        assert!(sink.errors.is_empty(), "{:?}", sink.errors);
        assert_eq!(sink.quads.len(), 3);
        assert_eq!(
            sink.quads[0].object,
            Term::plain_literal("line 1\nline \"2\"\n\nline 4")
        );
        // In a TriG block too, and the block still closes.
        let (got, errors) =
            tolerant_trig("<g> { <s> <p> \"x\ny\" .\n<t> <p> <o> . }\n<d> <p> <o> .\n");
        assert_eq!(errors, 0);
        let g = Some(Term::iri("g"));
        assert_eq!(
            got,
            [
                ("<s>".to_string(), g.clone()),
                ("<t>".to_string(), g),
                ("<d>".to_string(), None)
            ]
        );
    }

    #[test]
    fn an_unclosed_string_reaching_the_end_or_the_cap_costs_only_its_line() {
        use crate::parser::stream::MAX_LITERAL_SPAN;
        // No closing quote before the end of the input.
        let doc = "<a> <p> <o> .\n<s> <p> \"no end .\n<b> <p> <o> .\n<c> <p> <o> .\n";
        let mut sink = Tolerant::default();
        parse_reader(doc.as_bytes(), BlankLabeler::keep(), &mut sink).unwrap();
        let subjects: Vec<String> = sink.quads.iter().map(|q| q.subject.to_string()).collect();
        assert_eq!(subjects, ["<a>", "<b>", "<c>"], "{:?}", sink.errors);
        assert_eq!(sink.errors.len(), 1);
        assert_eq!(sink.errors[0].line, 2);
        assert!(sink.errors[0].message.contains("unterminated literal"));
        let err = parse_str(doc).unwrap_err();
        assert!(
            matches!(err, GStoreError::RdfParse { line: 2, .. }),
            "{err}"
        );

        // A quote far away: the string would run past the cap.
        let mut doc = String::from("<s> <p> \"far .\n");
        let filler = "<f> <p> <o> .\n";
        let n = MAX_LITERAL_SPAN / filler.len() + 10;
        for _ in 0..n {
            doc.push_str(filler);
        }
        doc.push_str("<z> <p> \"closed\" .\n");
        // A small read window: the replay crosses many refills.
        let reader = BufReader::with_capacity(7, doc.as_bytes());
        let mut sink = Tolerant::default();
        parse_reader(reader, BlankLabeler::keep(), &mut sink).unwrap();
        assert_eq!(sink.errors.len(), 1, "{:?}", sink.errors);
        assert_eq!(sink.errors[0].line, 1);
        assert!(
            sink.errors[0].message.contains("more than 256 KiB"),
            "{:?}",
            sink.errors
        );
        assert_eq!(sink.quads.len(), n + 1);
        assert_eq!(sink.quads[n].object, Term::plain_literal("closed"));
    }

    #[test]
    fn replays_keep_lines_bytes_and_bad_utf8_exact() {
        // The statement after a replayed one is reported on its own line,
        // and invalid UTF-8 inside the replayed text still fails its
        // statement.
        let mut doc =
            b"<s> <p> \"open .\n<a> <p> \"x\xff\" .\n<b> <p> <o> .\n<c> ?bad .\n".to_vec();
        doc.extend_from_slice(b"<d> <p> <o> .\n");
        let mut sink = Tolerant::default();
        parse_reader(&doc[..], BlankLabeler::keep(), &mut sink).unwrap();
        let subjects: Vec<String> = sink.quads.iter().map(|q| q.subject.to_string()).collect();
        assert_eq!(subjects, ["<b>", "<d>"], "{:?}", sink.errors);
        let lines: Vec<usize> = sink.errors.iter().map(|e| e.line).collect();
        assert_eq!(lines, [1, 2, 4], "{:?}", sink.errors);
        assert!(
            sink.errors[1].message.contains("UTF-8"),
            "{:?}",
            sink.errors
        );
    }

    #[test]
    fn a_bad_escape_leaves_the_parser_after_the_literal() {
        // A bad `\u` digit that is the closing quote, and a bad escape in a
        // long string whose text looks like statements.
        let doc = "<a> <p> \"\\u12\" . <x> <p> <o> .\n<b> <p> <o> .\n\
                   <c> <p> \"\"\"\\q\n<inside> <p> <o> .\n\"\"\" .\n<d> <p> <o> .\n\
                   <e> <p> <http://x/\\q\"> .\n<f> <p> <o> .\n";
        let mut sink = Tolerant::default();
        parse_reader(doc.as_bytes(), BlankLabeler::keep(), &mut sink).unwrap();
        let subjects: Vec<String> = sink.quads.iter().map(|q| q.subject.to_string()).collect();
        assert_eq!(subjects, ["<b>", "<d>", "<f>"]);
        assert_eq!(sink.errors.len(), 3);
    }

    #[test]
    fn tolerant_trig_recovery_follows_blocks_after_an_error_in_a_literal() {
        // A bad escape inside a literal on a block's last line: its `}`
        // still closes the block.
        let (got, errors) = tolerant_trig(
            "<g1> {\n<s1> <p> <o1> .\n<s2> <p> \"C:\\path\" }\n<s3> <p> <o3> .\n\
             <g2> { <s4> <p> <o4> . }\n<s5> <p> <o5> .\n",
        );
        let (g1, g2) = (Some(Term::iri("g1")), Some(Term::iri("g2")));
        assert_eq!(
            got,
            [
                ("<s1>".to_string(), g1),
                ("<s3>".to_string(), None),
                ("<s4>".to_string(), g2.clone()),
                ("<s5>".to_string(), None),
            ]
        );
        assert_eq!(errors, 1);
        // A block opened on the line of a bad statement is still opened.
        let (got, errors) = tolerant_trig(
            "@prefix ex: <http://e/> .\n\
             <s0> <p> \"bad\\q\" . <g2> {\n<a> <b> <c> .\n}\n\
             <s1> <p> \"bad\\q\" . ex:g {\n<d> <b> <c> .\n}\n\
             <s2> <p> \"bad\\q\" . GRAPH _:x { <e> <b> <c> . }\n\
             <s3> <p> \"bad\\q\" . { <f> <b> <c> . }\n\
             <z> <p> <o> .\n",
        );
        assert_eq!(
            got,
            [
                ("<a>".to_string(), g2),
                ("<d>".to_string(), Some(Term::iri("http://e/g"))),
                ("<e>".to_string(), Some(Term::Blank("x".into()))),
                ("<f>".to_string(), None),
                ("<z>".to_string(), None),
            ]
        );
        assert_eq!(errors, 4);
        // A block whose label cannot be read: its statements are errors,
        // not default-graph triples.
        let (got, errors) =
            tolerant_trig("\"lit\" {\n<a> <b> <c> .\n<d> <b> <c> .\n}\n<z> <p> <o> .\n");
        assert_eq!(got, [("<z>".to_string(), None)]);
        assert_eq!(errors, 3);
    }

    #[test]
    fn a_blank_node_label_does_not_end_with_a_dot() {
        let (got, errors) = tolerant_trig("<g> { <s> <p> _:b.}\n<g> { _:b <p> <o> . }\n");
        assert_eq!(errors, 0);
        assert_eq!(got.len(), 2);
        let mut sink = CollectQuads::default();
        parse_reader_trig(
            "<g> { <s> <p> _:b.}\n<g> { _:b <p> <o> . }\n".as_bytes(),
            BlankLabeler::keep(),
            &mut sink,
        )
        .unwrap();
        assert_eq!(sink.quads[0].object, Term::Blank("b".into()));
        assert_eq!(sink.quads[1].subject, Term::Blank("b".into()));
        let ts = parse_str("<s> <p> _:b.# note\n<s> <p> _:c.<s2> <p> _:a.b , _:a..b .").unwrap();
        let objects: Vec<Term> = ts.into_iter().map(|t| t.object).collect();
        assert_eq!(
            objects,
            ["b", "c", "a.b", "a..b"].map(|l| Term::Blank(l.into()))
        );
    }

    #[test]
    fn invalid_utf8_fails_only_its_statement() {
        let mut doc = b"<http://e/a> <http://e/p> \"ok\" .\n<http://e/b> <http://e/p> \"".to_vec();
        doc.extend_from_slice(b"\xff\xfe\" .\n<http://e/c> <http://e/p> \"ok\" .\n");
        let mut sink = Tolerant::default();
        parse_reader(doc.as_slice(), BlankLabeler::keep(), &mut sink).unwrap();
        assert_eq!(sink.quads.len(), 2);
        assert_eq!(sink.errors.len(), 1);
        assert!(sink.errors[0].message.contains("UTF-8"));
        let mut strict = CollectQuads::default();
        assert!(parse_reader(doc.as_slice(), BlankLabeler::keep(), &mut strict).is_err());
    }

    #[test]
    fn scoped_labels_prefix_explicit_and_minted_nodes() {
        let mut sink = CollectQuads::default();
        parse_reader(
            "_:x <http://e/p> [] .".as_bytes(),
            BlankLabeler::scoped("S1"),
            &mut sink,
        )
        .unwrap();
        assert_eq!(sink.quads[0].subject, Term::blank("S1_x"));
        assert_eq!(sink.quads[0].object, Term::blank("S1-0"));
    }
}
