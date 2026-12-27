//! SPARQL 1.1 Query Results serializers — the content-negotiation half of the
//! [`crate::server`] endpoint.
//!
//! A SELECT [`ResultSet`] (or an ASK boolean) is rendered into one of four
//! standard result formats:
//!
//! | [`ResultFormat`] | media type | spec |
//! |------------------|-----------|------|
//! | `Json` | `application/sparql-results+json` | SPARQL 1.1 Query Results JSON |
//! | `Xml`  | `application/sparql-results+xml`  | SPARQL Query Results XML Format |
//! | `Csv`  | `text/csv`                        | SPARQL 1.1 Query Results CSV |
//! | `Tsv`  | `text/tab-separated-values`       | SPARQL 1.1 Query Results TSV |
//!
//! Every writer streams row by row through a [`Write`] sink (one `write_all` per
//! row; the JSON one per some rows, `JSON_FLUSH` bytes together) so the same
//! code backs both the buffered (`Content-Length`) and the chunked
//! (`Transfer-Encoding: chunked`) response paths in `server.rs`.

use std::io::{self, Write};

use crate::json::Json;
use crate::model::term::KeyParts;
use crate::model::Term;
use crate::parser::ntriples::parse_term;
use crate::query::ResultSet;

/// The term a result cell names. A cell is a dictionary key
/// ([`Term::dict_key`]), so it is decoded as one first — exactly, an IRI a
/// lenient reader let in (holding `>`, say) included, which the N-Triples
/// reader would refuse and the serializers used to turn into a literal
/// (review query#15) — else read as N-Triples. `None` for a cell that is
/// neither (written as a plain literal of its text).
fn cell_term(cell: &str) -> Option<Term> {
    Term::from_dict_key(cell).or_else(|| parse_term(cell).ok())
}

/// A SPARQL Query Results serialization format.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResultFormat {
    /// SPARQL 1.1 Query Results JSON (the default).
    Json,
    /// SPARQL Query Results XML Format.
    Xml,
    /// SPARQL 1.1 Query Results CSV.
    Csv,
    /// SPARQL 1.1 Query Results TSV.
    Tsv,
}

impl ResultFormat {
    /// Choose a format from a `format=` query parameter (highest precedence),
    /// then an HTTP `Accept` header, falling back to [`ResultFormat::Json`] when
    /// neither names a recognized format (including `*/*` / absent).
    pub fn negotiate(format_param: Option<&str>, accept: Option<&str>) -> ResultFormat {
        if let Some(token) = format_param {
            if let Some(fmt) = ResultFormat::from_token(token) {
                return fmt;
            }
        }
        if let Some(accept) = accept {
            for media in accept.split(',') {
                // Drop any `;q=…` / parameters and normalize case.
                let m = media
                    .split(';')
                    .next()
                    .unwrap_or("")
                    .trim()
                    .to_ascii_lowercase();
                if let Some(fmt) = ResultFormat::from_media_type(&m) {
                    return fmt;
                }
            }
        }
        ResultFormat::Json
    }

    /// The `Content-Type` to advertise for this format.
    pub fn content_type(self) -> &'static str {
        match self {
            ResultFormat::Json => "application/sparql-results+json",
            ResultFormat::Xml => "application/sparql-results+xml",
            ResultFormat::Csv => "text/csv; charset=utf-8",
            ResultFormat::Tsv => "text/tab-separated-values; charset=utf-8",
        }
    }

    /// A short `format=` token (`json` / `xml` / `csv` / `tsv`) or a full media
    /// type.
    fn from_token(t: &str) -> Option<ResultFormat> {
        match t.trim().to_ascii_lowercase().as_str() {
            "json" | "application/sparql-results+json" | "application/json" => {
                Some(ResultFormat::Json)
            }
            "xml" | "application/sparql-results+xml" | "application/xml" | "text/xml" => {
                Some(ResultFormat::Xml)
            }
            "csv" | "text/csv" => Some(ResultFormat::Csv),
            "tsv" | "tab-separated-values" | "text/tab-separated-values" => Some(ResultFormat::Tsv),
            _ => None,
        }
    }

    /// A single (already lowercased) `Accept` media type.
    fn from_media_type(m: &str) -> Option<ResultFormat> {
        match m {
            "application/sparql-results+json" | "application/json" => Some(ResultFormat::Json),
            "application/sparql-results+xml" | "application/xml" | "text/xml" => {
                Some(ResultFormat::Xml)
            }
            "text/csv" => Some(ResultFormat::Csv),
            "text/tab-separated-values" => Some(ResultFormat::Tsv),
            _ => None,
        }
    }
}

/// Serialize a SELECT [`ResultSet`] in `fmt`, streaming its rows to `w` (see the
/// [module docs](self)).
pub fn write_select<W: Write>(fmt: ResultFormat, rs: &ResultSet, w: &mut W) -> io::Result<()> {
    match fmt {
        ResultFormat::Json => write_select_json(rs, w),
        ResultFormat::Xml => write_select_xml(rs, w),
        ResultFormat::Csv => write_select_csv(rs, w),
        ResultFormat::Tsv => write_select_tsv(rs, w),
    }
}

/// Serialize an ASK boolean in `fmt`.
pub fn write_ask<W: Write>(fmt: ResultFormat, value: bool, w: &mut W) -> io::Result<()> {
    match fmt {
        ResultFormat::Json => {
            w.write_all(format!("{{\"head\":{{}},\"boolean\":{value}}}").as_bytes())
        }
        ResultFormat::Xml => w.write_all(
            format!(
                "<?xml version=\"1.0\"?>\n\
                 <sparql xmlns=\"http://www.w3.org/2005/sparql-results#\">\n  \
                 <head></head>\n  <boolean>{value}</boolean>\n</sparql>\n"
            )
            .as_bytes(),
        ),
        ResultFormat::Csv => w.write_all(format!("{value}\r\n").as_bytes()),
        ResultFormat::Tsv => w.write_all(format!("{value}\n").as_bytes()),
    }
}

// --- JSON --------------------------------------------------------------------

/// How many bytes of rows the JSON writer collects before it writes them: rows
/// are short, and each write passes the byte budget and the response's framing.
const JSON_FLUSH: usize = 8 << 10;

/// The most the JSON writer's buffer keeps after a write: a long row's memory is
/// given back.
const JSON_KEEP: usize = 64 << 10;

/// SPARQL 1.1 Query Results JSON for a SELECT table. The rows are written into
/// one buffer, passed on once it holds [`JSON_FLUSH`] bytes and before a row
/// at least as long as that by itself: `w` sees everything but the current row
/// and at most [`JSON_FLUSH`] bytes before it, so it can refuse a result that
/// grows too large as early.
fn write_select_json<W: Write>(rs: &ResultSet, w: &mut W) -> io::Result<()> {
    let mut head = String::from("{\"head\":{\"vars\":[");
    for (i, v) in rs.vars.iter().enumerate() {
        if i > 0 {
            head.push(',');
        }
        head.push_str(&json_str(v));
    }
    head.push_str("]},\"results\":{\"bindings\":[");
    w.write_all(head.as_bytes())?;

    // `"name":` of each column.
    let names: Vec<String> = rs.vars.iter().map(|v| json_str(v) + ":").collect();
    let mut s = String::with_capacity(JSON_FLUSH);
    for (ri, row) in rs.rows.iter().enumerate() {
        let long = row.iter().flatten().map(String::len).sum::<usize>() >= JSON_FLUSH;
        if long && !s.is_empty() {
            w.write_all(s.as_bytes())?;
            s.clear();
        }
        if ri > 0 {
            s.push(',');
        }
        s.push('{');
        let mut first = true;
        for (name, cell) in names.iter().zip(row) {
            if let Some(val) = cell {
                if !first {
                    s.push(',');
                }
                first = false;
                s.push_str(name);
                push_binding_json(val, &mut s);
            }
        }
        s.push('}');
        if s.len() >= JSON_FLUSH {
            w.write_all(s.as_bytes())?;
            s.clear();
            s.shrink_to(JSON_KEEP);
        }
    }
    if !s.is_empty() {
        w.write_all(s.as_bytes())?;
    }
    w.write_all(b"]}}")
}

/// Append one result cell (an N-Triples surface term) as an RDF-term JSON
/// object, its parts taken from the cell itself where they are slices of it.
fn push_binding_json(cell: &str, out: &mut String) {
    let term;
    let parts = match KeyParts::of(cell) {
        Some(parts) => parts,
        None => {
            term = cell_term(cell);
            match &term {
                Some(Term::Iri(iri)) => KeyParts::Iri(iri),
                Some(Term::Blank(label)) => KeyParts::Blank(label),
                Some(Term::Literal {
                    value,
                    datatype,
                    lang,
                }) => KeyParts::Literal {
                    value,
                    datatype: datatype.as_deref(),
                    lang: lang.as_deref(),
                },
                // Not a term: a plain literal of the cell's text.
                None => KeyParts::Literal {
                    value: cell,
                    datatype: None,
                    lang: None,
                },
            }
        }
    };
    let (kind, value, more) = match parts {
        KeyParts::Iri(iri) => ("uri", iri, None),
        KeyParts::Blank(label) => ("bnode", label, None),
        KeyParts::Literal {
            value,
            datatype,
            lang,
        } => {
            let more = lang
                .map(|l| (",\"xml:lang\":", l))
                .or(datatype.map(|dt| (",\"datatype\":", dt)));
            ("literal", value, more)
        }
    };
    out.push_str("{\"type\":\"");
    out.push_str(kind);
    out.push_str("\",\"value\":");
    push_json_str(value, out);
    if let Some((name, value)) = more {
        out.push_str(name);
        push_json_str(value, out);
    }
    out.push('}');
}

/// Quote + escape a string as a JSON string literal (shared with `server.rs`).
pub(crate) fn json_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    push_json_str(s, &mut out);
    out
}

/// Append [`json_str`] of `s`: the runs between characters that need an escape
/// are copied whole. (Those are all ASCII, so a run ends at a character
/// boundary.)
fn push_json_str(s: &str, out: &mut String) {
    out.push('"');
    let bytes = s.as_bytes();
    let (mut from, mut at) = (0, 0);
    while at < bytes.len() {
        let next = bytes[at..].first_chunk();
        if next.is_some_and(|&next| !any_escaped(next)) {
            at += WORD;
            continue;
        }
        let end = bytes.len().min(at + WORD);
        for (i, &c) in (at..end).zip(&bytes[at..end]) {
            if c >= 0x20 && c != b'"' && c != b'\\' {
                continue;
            }
            out.push_str(&s[from..i]);
            from = i + 1;
            match c {
                b'"' => out.push_str("\\\""),
                b'\\' => out.push_str("\\\\"),
                b'\n' => out.push_str("\\n"),
                b'\r' => out.push_str("\\r"),
                b'\t' => out.push_str("\\t"),
                c => out.push_str(&format!("\\u{c:04x}")),
            }
        }
        at = end;
    }
    out.push_str(&s[from..]);
    out.push('"');
}

/// How many bytes [`any_escaped`] looks at.
const WORD: usize = 8;

/// Whether one of `bytes` needs an escape in a JSON string: a control character,
/// a quote or a backslash. (All of them at once: hardly any text has one.)
#[inline]
fn any_escaped(bytes: [u8; WORD]) -> bool {
    const EACH: u64 = 0x0101_0101_0101_0101;
    let word = u64::from_ne_bytes(bytes);
    // The high bit of a byte below `least`, up to 128, is set by this; one of a
    // byte that is not may be only where a byte below it is.
    let below =
        |word: u64, least: u8| word.wrapping_sub(EACH * u64::from(least)) & !word & (EACH << 7);
    let is = |c: u8| below(word ^ (EACH * u64::from(c)), 1);
    (below(word, 0x20) | is(b'"') | is(b'\\')) != 0
}

// --- XML ---------------------------------------------------------------------

/// SPARQL Query Results XML Format for a SELECT table.
fn write_select_xml<W: Write>(rs: &ResultSet, w: &mut W) -> io::Result<()> {
    let mut head = String::from(
        "<?xml version=\"1.0\"?>\n\
         <sparql xmlns=\"http://www.w3.org/2005/sparql-results#\">\n  <head>\n",
    );
    for v in &rs.vars {
        head.push_str(&format!("    <variable name={}/>\n", xml_attr(v)));
    }
    head.push_str("  </head>\n  <results>\n");
    w.write_all(head.as_bytes())?;

    for row in &rs.rows {
        let mut s = String::from("    <result>\n");
        for (ci, cell) in row.iter().enumerate() {
            if let Some(val) = cell {
                s.push_str(&format!(
                    "      <binding name={}>{}</binding>\n",
                    xml_attr(&rs.vars[ci]),
                    binding_xml(val)
                ));
            }
        }
        s.push_str("    </result>\n");
        w.write_all(s.as_bytes())?;
    }
    w.write_all(b"  </results>\n</sparql>\n")
}

/// One result cell as a SPARQL Results XML `<binding>` child element.
fn binding_xml(cell: &str) -> String {
    match cell_term(cell) {
        Some(Term::Iri(s)) => format!("<uri>{}</uri>", xml_text(&s)),
        Some(Term::Blank(l)) => format!("<bnode>{}</bnode>", xml_text(&l)),
        Some(Term::Literal {
            value,
            datatype,
            lang,
        }) => {
            if let Some(l) = lang {
                format!(
                    "<literal xml:lang={}>{}</literal>",
                    xml_attr(&l),
                    xml_text(&value)
                )
            } else if let Some(dt) = datatype {
                format!(
                    "<literal datatype={}>{}</literal>",
                    xml_attr(&dt),
                    xml_text(&value)
                )
            } else {
                format!("<literal>{}</literal>", xml_text(&value))
            }
        }
        None => format!("<literal>{}</literal>", xml_text(cell)),
    }
}

/// Escape text content for XML (`&`, `<`, `>`; see [`push_xml_char`]).
fn xml_text(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        push_xml_char(&mut out, c, false);
    }
    out
}

/// A double-quoted, escaped XML attribute value (`&`, `<`, `>`, `"`, and
/// tab / newline as character references; see [`push_xml_char`]).
fn xml_attr(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        push_xml_char(&mut out, c, true);
    }
    out.push('"');
    out
}

/// Append `c` to XML text (`attr`: to an attribute value) so the document
/// stays well-formed XML 1.0 and reads back as written (review query#15):
/// the markup characters as entities; a carriage return as `&#xD;` (and,
/// in an attribute, a tab and a newline as `&#x9;` / `&#xA;`), which an XML
/// parser would otherwise normalize away; and a character XML 1.0 cannot
/// hold at all, even as a reference (the C0 controls but tab, newline and
/// carriage return, U+FFFE, U+FFFF), as U+FFFD — the JSON format carries
/// such a value exactly.
fn push_xml_char(out: &mut String, c: char, attr: bool) {
    match c {
        '&' => out.push_str("&amp;"),
        '<' => out.push_str("&lt;"),
        '>' => out.push_str("&gt;"),
        '"' if attr => out.push_str("&quot;"),
        '\r' => out.push_str("&#xD;"),
        '\t' if attr => out.push_str("&#x9;"),
        '\n' if attr => out.push_str("&#xA;"),
        '\t' | '\n' => out.push(c),
        c if c < ' ' || c == '\u{FFFE}' || c == '\u{FFFF}' => out.push('\u{FFFD}'),
        c => out.push(c),
    }
}

// --- CSV ---------------------------------------------------------------------

/// SPARQL 1.1 Query Results CSV (RFC 4180 quoting, CRLF line endings).
fn write_select_csv<W: Write>(rs: &ResultSet, w: &mut W) -> io::Result<()> {
    let mut head = String::new();
    for (i, v) in rs.vars.iter().enumerate() {
        if i > 0 {
            head.push(',');
        }
        head.push_str(&csv_field(v));
    }
    head.push_str("\r\n");
    w.write_all(head.as_bytes())?;

    for row in &rs.rows {
        let mut s = String::new();
        for (i, cell) in row.iter().enumerate() {
            if i > 0 {
                s.push(',');
            }
            if let Some(val) = cell {
                s.push_str(&csv_field(&csv_value(val)));
            }
        }
        s.push_str("\r\n");
        w.write_all(s.as_bytes())?;
    }
    Ok(())
}

/// A cell's bare CSV value: IRIs and literal lexical forms carry no syntax,
/// blank nodes keep their `_:` prefix.
fn csv_value(cell: &str) -> String {
    match cell_term(cell) {
        Some(Term::Iri(s)) => s,
        Some(Term::Blank(l)) => format!("_:{l}"),
        Some(Term::Literal { value, .. }) => value,
        None => cell.to_string(),
    }
}

/// RFC 4180 field quoting: wrap in `"…"` and double inner quotes when the value
/// contains a quote, comma, or line break.
fn csv_field(s: &str) -> String {
    if s.contains(['"', ',', '\n', '\r']) {
        let mut out = String::with_capacity(s.len() + 2);
        out.push('"');
        for c in s.chars() {
            if c == '"' {
                out.push('"');
            }
            out.push(c);
        }
        out.push('"');
        out
    } else {
        s.to_string()
    }
}

// --- TSV ---------------------------------------------------------------------

/// SPARQL 1.1 Query Results TSV: `?var`-prefixed header, Turtle-encoded terms,
/// tab-separated columns, LF rows.
fn write_select_tsv<W: Write>(rs: &ResultSet, w: &mut W) -> io::Result<()> {
    let mut head = String::new();
    for (i, v) in rs.vars.iter().enumerate() {
        if i > 0 {
            head.push('\t');
        }
        head.push('?');
        head.push_str(v);
    }
    head.push('\n');
    w.write_all(head.as_bytes())?;

    for row in &rs.rows {
        let mut s = String::new();
        for (i, cell) in row.iter().enumerate() {
            if i > 0 {
                s.push('\t');
            }
            if let Some(val) = cell {
                s.push_str(&tsv_value(val));
            }
        }
        s.push('\n');
        w.write_all(s.as_bytes())?;
    }
    Ok(())
}

/// A cell as a Turtle/SPARQL term (`<iri>`, `"lit"^^<dt>` / `"lit"@lang`,
/// `_:bnode`), through the shared escaping serializer
/// ([`Term::to_ntriples`]): no tab, newline or unescaped `>` inside a term.
fn tsv_value(cell: &str) -> String {
    cell_term(cell)
        .unwrap_or_else(|| Term::plain_literal(cell))
        .to_ntriples()
}

// --- upstream gStore's JSON shapes --------------------------------------------
//
// The upstream `/api` protocol ([`crate::gapi`]) does not use SPARQL 1.1
// Results JSON but gStore's own variant (`ResultSet::to_JSON`,
// `src/Query/ResultSet.cpp` ~388-600):
//
// ```json
// {"head":{"link":[],"vars":["x"]},
//  "results":{"bindings":[{"x":{"type":"typed-literal","datatype":"…#integer","value":"5"}}]}}
// ```
//
// * an IRI is `{"type":"uri","value":…}` (angle brackets stripped);
// * a plain literal is `{"type":"literal","value":…}`, a language-tagged one
//   adds `"lang"` (not SPARQL's `"xml:lang"`);
// * a datatyped literal is `{"type":"typed-literal","datatype":…,"value":…}`;
// * a blank node is `{"type":"bnode","value":"_:label"}` — the value keeps
//   upstream's `_:` form; upstream itself labels these `"error"` (blank nodes
//   fall through its type dispatch), which is a bug this rewrite does not copy;
// * an unbound variable is omitted from its row, and a row with no bound
//   variable at all is dropped (as upstream does).
//
// ASK is answered as a one-row table over the variable `_askResult` holding
// `"true"`/`"false"^^xsd:boolean` (`GeneralEvaluation.cpp` ~3270-3290).

/// `xsd:boolean`, the datatype of upstream's `_askResult`.
const XSD_BOOLEAN: &str = "http://www.w3.org/2001/XMLSchema#boolean";

/// One result cell (an N-Triples surface term) in upstream gStore's JSON
/// encoding (see the section comment above).
pub fn upstream_binding(cell: &str) -> Json {
    let (kind, value, datatype, lang) = match cell_term(cell) {
        Some(Term::Iri(s)) => ("uri", s, None, None),
        Some(Term::Blank(l)) => ("bnode", format!("_:{l}"), None, None),
        Some(Term::Literal {
            value,
            datatype,
            lang,
        }) => match (datatype, lang) {
            (_, Some(l)) => ("literal", value, None, Some(l)),
            (Some(dt), None) => ("typed-literal", value, Some(dt), None),
            (None, None) => ("literal", value, None, None),
        },
        None => ("literal", cell.to_string(), None, None),
    };
    let mut b = Json::obj().with("type", kind);
    if let Some(dt) = datatype {
        b.set("datatype", dt);
    }
    b.set("value", value);
    if let Some(l) = lang {
        b.set("lang", l);
    }
    b
}

/// A SELECT table in upstream gStore's JSON shape (`head.link`, `head.vars`,
/// `results.bindings`), emitting at most `limit` rows (all when `None`).
pub fn upstream_select_json(rs: &ResultSet, limit: Option<usize>) -> Json {
    let vars: Vec<Json> = rs.vars.iter().map(|v| Json::from(v.as_str())).collect();
    let mut bindings = Vec::new();
    for row in rs.rows.iter().take(limit.unwrap_or(usize::MAX)) {
        let mut b = Json::obj();
        for (ci, cell) in row.iter().enumerate() {
            if let (Some(val), Some(var)) = (cell, rs.vars.get(ci)) {
                b.set(var.as_str(), upstream_binding(val));
            }
        }
        if b.as_object().is_some_and(|e| !e.is_empty()) {
            bindings.push(b);
        }
    }
    Json::obj()
        .with(
            "head",
            Json::obj()
                .with("link", Json::arr())
                .with("vars", Json::Arr(vars)),
        )
        .with("results", Json::obj().with("bindings", Json::Arr(bindings)))
}

/// A SELECT table in upstream's `format=n-triple` shape
/// (`ResultSet::to_NT_TRIPLE_JSON`): `head` is the list of `?`-prefixed
/// variable names and `results` a list of rows, each the list of its bound
/// cells as upstream stores terms (upstream skips unbound cells within a
/// row; so does this): IRIs and blank nodes in N-Triples form, a literal
/// as its lexical form between `"` **unescaped**, then its `@lang` or
/// `^^<datatype>` (`upstream_term_text`) — so a client strips the quotes
/// off a graph function's value to get its JSON. At most `limit` rows.
pub fn upstream_ntriple_json(rs: &ResultSet, limit: Option<usize>) -> Json {
    let head: Vec<Json> = rs
        .vars
        .iter()
        .map(|v| Json::from(format!("?{v}")))
        .collect();
    let mut rows = Vec::new();
    for row in rs.rows.iter().take(limit.unwrap_or(usize::MAX)) {
        let cells: Vec<Json> = row
            .iter()
            .flatten()
            .filter(|c| !c.is_empty())
            .map(|c| Json::from(upstream_term_text(c)))
            .collect();
        if !cells.is_empty() {
            rows.push(Json::Arr(cells));
        }
    }
    Json::obj()
        .with("head", Json::Arr(head))
        .with("results", Json::Arr(rows))
}

/// A result cell (an N-Triples term) as upstream keeps it in a result set
/// and `to_NT_TRIPLE_JSON` prints it: upstream stores a literal's lexical
/// form unescaped (its parser decodes the escapes) and wraps it in `"`
/// as is, before the `@lang` / `^^<datatype>`; other terms are unchanged.
/// (The `n-triple-file` output escapes again, `NodeUtil::node2string`, as
/// [`upstream_tsv`] does.)
fn upstream_term_text(cell: &str) -> String {
    match cell_term(cell) {
        Some(Term::Literal {
            value,
            datatype,
            lang,
        }) => match (lang, datatype) {
            (Some(l), _) => format!("\"{value}\"@{l}"),
            (None, Some(dt)) => format!("\"{value}\"^^<{dt}>"),
            (None, None) => format!("\"{value}\""),
        },
        _ => cell.to_string(),
    }
}

/// The text of upstream's `format=n-triple-file` output (`ResultSet::output`):
/// a tab-separated header of `?`-prefixed variables, then one line per row
/// of tab-separated N-Triples terms (empty for an unbound cell), or
/// `[empty result]` when there are no rows.
pub fn upstream_tsv(rs: &ResultSet) -> String {
    if rs.rows.is_empty() {
        return "[empty result]\n".to_string();
    }
    let mut out = rs
        .vars
        .iter()
        .map(|v| format!("?{v}"))
        .collect::<Vec<_>>()
        .join("\t");
    out.push('\n');
    for row in &rs.rows {
        // Each term through the escaping serializer, so no cell holds a
        // tab or a newline (review query#15).
        let cells: Vec<String> = row
            .iter()
            .map(|c| match c.as_deref() {
                None => String::new(),
                Some(c) => cell_term(c).map_or_else(|| c.to_string(), |t| t.to_ntriples()),
            })
            .collect();
        out.push_str(&cells.join("\t"));
        out.push('\n');
    }
    out
}

/// An ASK answer as upstream's one-row `_askResult` table.
pub fn upstream_ask_result(value: bool) -> ResultSet {
    let mut rs = ResultSet::new(vec!["_askResult".to_string()]);
    rs.rows
        .push(vec![Some(format!("\"{value}\"^^<{XSD_BOOLEAN}>"))]);
    rs
}

/// CONSTRUCT / DESCRIBE triples as a `s`, `p`, `o` table (a Rust extension:
/// upstream has no graph-returning query forms).
pub fn triples_as_result_set(triples: &[crate::model::Triple]) -> ResultSet {
    let mut rs = ResultSet::new(vec!["s".to_string(), "p".to_string(), "o".to_string()]);
    for t in triples {
        rs.rows.push(vec![
            Some(t.subject.to_string()),
            Some(t.predicate.to_string()),
            Some(t.object.to_string()),
        ]);
    }
    rs
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> ResultSet {
        let mut rs = ResultSet::new(vec!["x".to_string(), "y".to_string()]);
        // Row 1: an IRI and a plain literal containing a comma and a quote.
        rs.rows.push(vec![
            Some("<http://ex/a>".to_string()),
            Some("\"he said \\\"hi\\\", ok\"".to_string()),
        ]);
        // Row 2: an IRI with y unbound, plus a typed literal swapped in for x.
        rs.rows.push(vec![Some("<http://ex/b>".to_string()), None]);
        rs
    }

    fn render(fmt: ResultFormat, rs: &ResultSet) -> String {
        let mut buf = Vec::new();
        write_select(fmt, rs, &mut buf).unwrap();
        String::from_utf8(buf).unwrap()
    }

    #[test]
    fn negotiate_param_beats_accept_and_defaults_to_json() {
        assert_eq!(
            ResultFormat::negotiate(Some("csv"), None),
            ResultFormat::Csv
        );
        assert_eq!(
            ResultFormat::negotiate(Some("xml"), Some("text/csv")),
            ResultFormat::Xml
        );
        assert_eq!(
            ResultFormat::negotiate(None, Some("application/sparql-results+xml")),
            ResultFormat::Xml
        );
        // Unknown leading types are skipped; the first known one wins.
        assert_eq!(
            ResultFormat::negotiate(None, Some("text/html, text/csv;q=0.9")),
            ResultFormat::Csv
        );
        assert_eq!(
            ResultFormat::negotiate(None, Some("*/*")),
            ResultFormat::Json
        );
        assert_eq!(ResultFormat::negotiate(None, None), ResultFormat::Json);
        assert_eq!(
            ResultFormat::negotiate(Some("garbage"), None),
            ResultFormat::Json
        );
    }

    #[test]
    fn csv_header_quotes_and_unbound() {
        let csv = render(ResultFormat::Csv, &sample());
        let mut lines = csv.split("\r\n");
        assert_eq!(lines.next().unwrap(), "x,y");
        // The literal value (lexical only) has a comma + quotes, so it is quoted.
        assert_eq!(lines.next().unwrap(), r#"http://ex/a,"he said ""hi"", ok""#);
        // y is unbound -> empty trailing field.
        assert_eq!(lines.next().unwrap(), "http://ex/b,");
    }

    #[test]
    fn tsv_uses_turtle_terms_and_question_header() {
        let tsv = render(ResultFormat::Tsv, &sample());
        let mut lines = tsv.split('\n');
        assert_eq!(lines.next().unwrap(), "?x\t?y");
        // IRIs keep angle brackets; literals keep quotes (inner quotes escaped).
        assert_eq!(
            lines.next().unwrap(),
            "<http://ex/a>\t\"he said \\\"hi\\\", ok\""
        );
        assert_eq!(lines.next().unwrap(), "<http://ex/b>\t");
    }

    #[test]
    fn xml_is_well_formed_with_typed_terms() {
        let mut rs = ResultSet::new(vec!["n".to_string(), "t".to_string()]);
        rs.rows.push(vec![
            Some("<http://ex/a>".to_string()),
            Some("\"42\"^^<http://www.w3.org/2001/XMLSchema#integer>".to_string()),
        ]);
        let xml = render(ResultFormat::Xml, &rs);
        assert!(xml.starts_with("<?xml version=\"1.0\"?>"));
        assert!(xml.contains("<variable name=\"n\"/>"));
        assert!(xml.contains("<uri>http://ex/a</uri>"));
        assert!(xml.contains(
            "<literal datatype=\"http://www.w3.org/2001/XMLSchema#integer\">42</literal>"
        ));
        assert!(xml.trim_end().ends_with("</sparql>"));
    }

    #[test]
    fn xml_escapes_markup_in_values() {
        let mut rs = ResultSet::new(vec!["v".to_string()]);
        rs.rows.push(vec![Some("\"a < b & c > d\"".to_string())]);
        let xml = render(ResultFormat::Xml, &rs);
        assert!(xml.contains("<literal>a &lt; b &amp; c &gt; d</literal>"));
    }

    #[test]
    fn json_matches_existing_envelope() {
        let mut rs = ResultSet::new(vec!["o".to_string()]);
        rs.rows.push(vec![Some("<http://ex/b>".to_string())]);
        let json = render(ResultFormat::Json, &rs);
        assert_eq!(
            json,
            "{\"head\":{\"vars\":[\"o\"]},\"results\":{\"bindings\":\
             [{\"o\":{\"type\":\"uri\",\"value\":\"http://ex/b\"}}]}}"
        );
    }

    /// The JSON a cell and a row had before the writer took them apart as
    /// slices: a term, a string per part and one `format!` per cell.
    fn plain_binding(cell: &str) -> String {
        let quoted = |s: &str| {
            let mut out = String::from("\"");
            for c in s.chars() {
                match c {
                    '"' => out.push_str("\\\""),
                    '\\' => out.push_str("\\\\"),
                    '\n' => out.push_str("\\n"),
                    '\r' => out.push_str("\\r"),
                    '\t' => out.push_str("\\t"),
                    c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
                    c => out.push(c),
                }
            }
            out + "\""
        };
        let object = |kind: &str, value: &str, more: Option<(&str, &str)>| {
            let more = more.map_or(String::new(), |(k, v)| format!(",\"{k}\":{}", quoted(v)));
            format!("{{\"type\":\"{kind}\",\"value\":{}{more}}}", quoted(value))
        };
        match cell_term(cell) {
            Some(Term::Iri(s)) => object("uri", &s, None),
            Some(Term::Blank(l)) => object("bnode", &l, None),
            Some(Term::Literal {
                value,
                lang: Some(l),
                ..
            }) => object("literal", &value, Some(("xml:lang", &l))),
            Some(Term::Literal {
                value, datatype, ..
            }) => object(
                "literal",
                &value,
                datatype.as_deref().map(|dt| ("datatype", dt)),
            ),
            None => object("literal", cell, None),
        }
    }

    /// SplitMix64.
    struct Rng(u64);
    impl Rng {
        fn below(&mut self, n: usize) -> usize {
            self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            ((z ^ (z >> 31)) % n as u64) as usize
        }
        /// A string with quotes, backslashes, controls, brackets and
        /// characters of every UTF-8 length.
        fn text(&mut self) -> String {
            const PARTS: &[&str] = &[
                "a",
                "bc",
                " ",
                "\"",
                "\\",
                "\n",
                "\r",
                "\t",
                "\u{1}",
                "\u{1f}",
                "\u{7f}",
                "<",
                ">",
                "@",
                "^^",
                "_:",
                "\u{e9}",
                "\u{4e2d}",
                "\u{1f600}",
                "\u{2028}",
            ];
            (0..self.below(9))
                .map(|_| PARTS[self.below(PARTS.len())])
                .collect()
        }
        /// A dictionary key, or now and then a string that is none.
        fn cell(&mut self) -> String {
            let text = self.text();
            let term = match self.below(9) {
                0 | 1 => Term::Iri(text),
                2 => Term::Blank(text),
                3 | 4 => Term::plain_literal(text),
                5 => Term::typed_literal(text, self.text()),
                6 => Term::Literal {
                    value: text,
                    datatype: None,
                    lang: Some(self.text()),
                },
                7 => return text,
                // A key cut short.
                _ => {
                    let key = Term::typed_literal(text, "http://ex/dt").dict_key();
                    let n = self.below(key.chars().count() + 1);
                    return key.chars().take(n).collect();
                }
            };
            term.dict_key()
        }
    }

    /// Every byte that needs an escape, and those next to them that do not, at each
    /// place of a word, before, after and between text of more than one byte a
    /// character.
    #[test]
    fn json_strings_are_escaped_wherever_the_byte_is() {
        let escaped = |c: char| match c {
            '"' => "\\\"".to_string(),
            '\\' => "\\\\".to_string(),
            '\n' => "\\n".to_string(),
            '\r' => "\\r".to_string(),
            '\t' => "\\t".to_string(),
            c if c < ' ' => format!("\\u{:04x}", c as u32),
            c => c.to_string(),
        };
        let all = (0..0x180).filter_map(char::from_u32);
        for (i, c) in all.enumerate() {
            for at in 0..=2 * WORD {
                let mut s = "\u{e9}\u{4e2d}abcdefgh\u{1f600}ijklmnopq".to_string();
                let at = (0..=at).rev().find(|&at| s.is_char_boundary(at)).unwrap();
                s.insert(at, c);
                s.push_str(&"xyz\u{0}w"[..i % 5]);
                let mut out = String::from("before");
                push_json_str(&s, &mut out);
                let want: String = s.chars().map(escaped).collect();
                assert_eq!(out, format!("before\"{want}\""));
            }
        }
    }

    #[test]
    fn json_cells_are_written_as_their_terms() {
        let mut rng = Rng(5);
        for _ in 0..20_000 {
            let cell = rng.cell();
            let mut out = String::new();
            push_binding_json(&cell, &mut out);
            assert_eq!(out, plain_binding(&cell), "{cell:?}");
        }
    }

    /// Remembers the length of each write, and refuses the one that passes
    /// `limit` bytes.
    struct Writes {
        bytes: Vec<u8>,
        lens: Vec<usize>,
        limit: usize,
    }

    impl Write for Writes {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            if self.bytes.len() + buf.len() > self.limit {
                return Err(io::Error::other("over the limit"));
            }
            self.bytes.extend_from_slice(buf);
            self.lens.push(buf.len());
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn json_rows_are_written_together_and_long_ones_alone() {
        let mut rng = Rng(6);
        let vars: Vec<String> = ["x", "q\"uote", "z"].map(String::from).to_vec();
        for round in 0..30 {
            let mut rs = ResultSet::new(vars.clone());
            for _ in 0..rng.below(3) * rng.below(400) {
                let row = (0..3)
                    .map(|_| (rng.below(4) > 0).then(|| rng.cell()))
                    .collect();
                rs.rows.push(row);
                if rng.below(100) == 0 {
                    let long = "l\"".repeat(JSON_FLUSH);
                    let long = Term::plain_literal(long).dict_key();
                    rs.rows.push(vec![None, Some(long), Some(rng.cell())]);
                }
            }
            let rows: Vec<String> = rs
                .rows
                .iter()
                .map(|row| {
                    let cells: Vec<String> = row
                        .iter()
                        .zip(&vars)
                        .filter_map(|(cell, var)| {
                            let cell = plain_binding(cell.as_deref()?);
                            Some(format!("{}:{cell}", json_str(var)))
                        })
                        .collect();
                    format!("{{{}}}", cells.join(","))
                })
                .collect();
            let expected = format!(
                "{{\"head\":{{\"vars\":[\"x\",\"q\\\"uote\",\"z\"]}},\"results\":{{\"bindings\":[{}]}}}}",
                rows.join(",")
            );
            let mut w = Writes {
                bytes: Vec::new(),
                lens: Vec::new(),
                limit: usize::MAX,
            };
            write_select(ResultFormat::Json, &rs, &mut w).unwrap();
            assert_eq!(String::from_utf8(w.bytes).unwrap(), expected, "{round}");
            // The head, the end, the last rows, and at most two writes per
            // long row: every other one has JSON_FLUSH bytes.
            let long = rows.iter().filter(|r| r.len() >= JSON_FLUSH).count();
            assert!(w.lens.len() <= 3 + 2 * long + expected.len() / JSON_FLUSH);
            // The byte budget sees the same total: one byte less is refused.
            for (limit, fits) in [(expected.len(), true), (expected.len() - 1, false)] {
                let mut w = Writes {
                    bytes: Vec::new(),
                    lens: Vec::new(),
                    limit,
                };
                let written = write_select(ResultFormat::Json, &rs, &mut w);
                assert_eq!(written.is_ok(), fits, "{round}");
            }
        }
    }

    /// A long row does not go into the buffer behind the rows before it.
    #[test]
    fn json_rows_before_a_long_one_are_written_first() {
        let mut rs = ResultSet::new(vec!["x".into()]);
        rs.rows.push(vec![Some("\"short\"".into())]);
        rs.rows
            .push(vec![Some(format!("\"{}\"", "l".repeat(5 * JSON_FLUSH)))]);
        rs.rows.push(vec![Some("\"short\"".into())]);
        let mut w = Writes {
            bytes: Vec::new(),
            lens: Vec::new(),
            limit: usize::MAX,
        };
        write_select(ResultFormat::Json, &rs, &mut w).unwrap();
        // The head, a row, the long row, a row, the end.
        assert_eq!(w.lens.len(), 5, "{:?}", w.lens);
        assert!(
            w.lens[2] > 5 * JSON_FLUSH && w.lens[1] < 100,
            "{:?}",
            w.lens
        );
    }

    #[test]
    fn ask_formats() {
        let mut buf = Vec::new();
        write_ask(ResultFormat::Json, true, &mut buf).unwrap();
        assert_eq!(
            String::from_utf8(buf).unwrap(),
            "{\"head\":{},\"boolean\":true}"
        );

        let mut buf = Vec::new();
        write_ask(ResultFormat::Csv, false, &mut buf).unwrap();
        assert_eq!(String::from_utf8(buf).unwrap(), "false\r\n");

        let mut buf = Vec::new();
        write_ask(ResultFormat::Xml, true, &mut buf).unwrap();
        let xml = String::from_utf8(buf).unwrap();
        assert!(xml.contains("<boolean>true</boolean>"));
    }

    // --- upstream gStore JSON ---------------------------------------------

    #[test]
    fn upstream_term_encodings() {
        let enc = |cell: &str| upstream_binding(cell).to_string();
        assert_eq!(
            enc("<http://ex/a>"),
            r#"{"type":"uri","value":"http://ex/a"}"#
        );
        assert_eq!(enc("\"plain\""), r#"{"type":"literal","value":"plain"}"#);
        assert_eq!(
            enc("\"chat\"@fr"),
            r#"{"type":"literal","value":"chat","lang":"fr"}"#
        );
        assert_eq!(
            enc("\"5\"^^<http://www.w3.org/2001/XMLSchema#integer>"),
            r#"{"type":"typed-literal","datatype":"http://www.w3.org/2001/XMLSchema#integer","value":"5"}"#
        );
        assert_eq!(enc("_:b7"), r#"{"type":"bnode","value":"_:b7"}"#);
        // Escapes are decoded into the value, then JSON-escaped.
        assert_eq!(
            enc("\"a\\\"b\\nc\""),
            r#"{"type":"literal","value":"a\"b\nc"}"#
        );
    }

    #[test]
    fn upstream_select_shape_drops_empty_rows_and_honours_the_limit() {
        let mut rs = sample();
        rs.rows.push(vec![None, None]); // no bound variable: dropped
        rs.rows.push(vec![Some("<http://ex/c>".to_string()), None]);
        let j = upstream_select_json(&rs, None);
        assert_eq!(
            j.get("head").unwrap().to_string(),
            r#"{"link":[],"vars":["x","y"]}"#
        );
        let b = j
            .get("results")
            .unwrap()
            .get("bindings")
            .unwrap()
            .as_array()
            .unwrap();
        assert_eq!(b.len(), 3);
        assert!(b[1].get("y").is_none(), "unbound cells are omitted");
        assert_eq!(
            b[0].get("y").unwrap().get("value").unwrap().as_str(),
            Some("he said \"hi\", ok")
        );
        // The limit counts rows before empty ones are dropped (as upstream).
        let j = upstream_select_json(&rs, Some(3));
        assert_eq!(
            j.get("results")
                .unwrap()
                .get("bindings")
                .unwrap()
                .as_array()
                .unwrap()
                .len(),
            2
        );
    }

    #[test]
    fn upstream_ntriple_shapes() {
        let rs = sample();
        let j = upstream_ntriple_json(&rs, None);
        assert_eq!(j.get("head").unwrap().to_string(), r#"["?x","?y"]"#);
        // Literals as upstream prints them: the lexical form unescaped.
        assert_eq!(
            j.get("results").unwrap().to_string(),
            r#"[["<http://ex/a>","\"he said \"hi\", ok\""],["<http://ex/b>"]]"#
        );
        let cells = |cells: &[&str]| {
            let rs = ResultSet {
                vars: vec!["x".into()],
                rows: cells.iter().map(|c| vec![Some(c.to_string())]).collect(),
            };
            upstream_ntriple_json(&rs, None)
                .get("results")
                .unwrap()
                .as_array()
                .unwrap()
                .iter()
                .map(|r| r.as_array().unwrap()[0].as_str().unwrap().to_string())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            cells(&[
                r#""{\"paths\":[{\"src\":\"<Eve>\",\"length\":2}]}""#,
                "\"a\\nb\"@en",
                "\"5\"^^<http://www.w3.org/2001/XMLSchema#integer>",
                "_:b0",
            ]),
            [
                r#""{"paths":[{"src":"<Eve>","length":2}]}""#,
                "\"a\nb\"@en",
                "\"5\"^^<http://www.w3.org/2001/XMLSchema#integer>",
                "_:b0",
            ]
        );
        assert_eq!(
            upstream_ntriple_json(&rs, Some(1))
                .get("results")
                .unwrap()
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            upstream_tsv(&rs),
            "?x\t?y\n<http://ex/a>\t\"he said \\\"hi\\\", ok\"\n<http://ex/b>\t\n"
        );
        assert_eq!(
            upstream_tsv(&ResultSet::new(vec!["x".into()])),
            "[empty result]\n"
        );
    }

    #[test]
    fn upstream_ask_and_graph_tables() {
        let rs = upstream_ask_result(true);
        assert_eq!(rs.vars, vec!["_askResult"]);
        assert_eq!(
            upstream_select_json(&rs, None).sorted().to_string(),
            r#"{"head":{"link":[],"vars":["_askResult"]},"results":{"bindings":[{"_askResult":{"datatype":"http://www.w3.org/2001/XMLSchema#boolean","type":"typed-literal","value":"true"}}]}}"#
        );
        let t = crate::model::Triple::new(
            Term::iri("http://ex/s"),
            Term::iri("http://ex/p"),
            Term::plain_literal("o"),
        );
        let rs = triples_as_result_set(&[t]);
        assert_eq!(rs.vars, vec!["s", "p", "o"]);
        assert_eq!(rs.rows[0][2].as_deref(), Some("\"o\""));
    }
}
