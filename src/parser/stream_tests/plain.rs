//! The Turtle / TriG reader's shortcut for plain N-Triples statements
//! (`turtle::plain_statement`) against its general reader: whatever the
//! input, the read window, the token limit and the sink's mode, both report
//! the same statements, with the same lines, and the same errors, in the same
//! order, and end the same way.

use std::io::{self, BufRead, BufReader, Read};

use super::{Rng, Trickle};
use crate::error::Result;
use crate::parser::nquads::Quad;
use crate::parser::stream::{StatementSink, SyntaxError, DEFAULT_WINDOW};
use crate::parser::turtle::parse_reader_counted;

/// What a sink saw.
#[derive(Debug, PartialEq)]
enum Event {
    Statement(usize, Vec<Quad>),
    Error(SyntaxError),
}

struct Recorder {
    events: Vec<Event>,
    line: usize,
    tolerant: bool,
    max_token: usize,
}

impl StatementSink for Recorder {
    fn statement(&mut self, quads: &mut Vec<Quad>) -> Result<()> {
        let quads = std::mem::take(quads);
        self.events.push(Event::Statement(self.line, quads));
        Ok(())
    }
    fn at_line(&mut self, line: usize) {
        self.line = line;
    }
    fn error(&mut self, err: SyntaxError) -> Result<()> {
        let e = err.to_error();
        self.events.push(Event::Error(err));
        if self.tolerant {
            Ok(())
        } else {
            Err(e)
        }
    }
    fn max_token_bytes(&self) -> usize {
        self.max_token
    }
}

/// How a document is read.
#[derive(Debug, Clone, Copy)]
struct Mode {
    trig: bool,
    tolerant: bool,
    max_token: usize,
}

const STRICT: Mode = Mode {
    trig: false,
    tolerant: false,
    max_token: usize::MAX,
};
const TOLERANT: Mode = Mode {
    tolerant: true,
    ..STRICT
};

/// The events and the result of one parse, and how many statements took the
/// shortcut.
fn read<R: BufRead>(
    reader: R,
    mode: Mode,
    plain: bool,
) -> (Vec<Event>, std::result::Result<(), String>, usize) {
    let mut sink = Recorder {
        events: Vec::new(),
        line: 0,
        tolerant: mode.tolerant,
        max_token: mode.max_token,
    };
    let (result, [taken, _]) = parse_reader_counted(reader, mode.trig, plain, &mut sink);
    (sink.events, result.map_err(|e| e.to_string()), taken)
}

/// Read `doc` whole with both readers: the same outcome. How many statements
/// took the shortcut.
fn same(doc: &[u8], mode: Mode) -> usize {
    let (events, result, none) = read(doc, mode, false);
    assert_eq!(none, 0);
    let (got, got_result, taken) = read(doc, mode, true);
    let text = String::from_utf8_lossy(doc);
    assert_eq!(got, events, "{mode:?}\n{text}");
    assert_eq!(got_result, result, "{mode:?}\n{text}");
    taken
}

fn trickle_bytes(doc: &[u8], seed: u64, window: usize) -> BufReader<Trickle> {
    BufReader::with_capacity(
        window,
        Trickle {
            data: doc.to_vec(),
            pos: 0,
            rng: Rng(seed | 1),
        },
    )
}

/// A reader over `parts`, whose `fill_buf` hands out one part at a time: the
/// buffer ends exactly where a part does.
struct Parts<'a> {
    parts: Vec<&'a [u8]>,
}

impl Read for Parts<'_> {
    fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
        unreachable!("the readers use fill_buf");
    }
}

impl BufRead for Parts<'_> {
    fn fill_buf(&mut self) -> io::Result<&[u8]> {
        while self.parts.last().is_some_and(|p| p.is_empty()) {
            self.parts.pop();
        }
        Ok(self.parts.last().copied().unwrap_or(&[]))
    }
    fn consume(&mut self, n: usize) {
        if n > 0 {
            let part = self.parts.last_mut().expect("consumed what was shown");
            *part = &part[n..];
        }
    }
}

/// `doc` cut at up to `cuts` random places.
fn cut<'a>(doc: &'a [u8], r: &mut Rng, cuts: usize) -> Parts<'a> {
    let mut at: Vec<usize> = (0..r.below(cuts + 1))
        .map(|_| r.below(doc.len() + 1))
        .collect();
    at.push(0);
    at.push(doc.len());
    at.sort_unstable();
    let mut parts: Vec<&[u8]> = at.windows(2).map(|w| &doc[w[0]..w[1]]).collect();
    parts.reverse();
    Parts { parts }
}

/// A term or a line the shortcut takes, or nearly takes.
fn plain_term(r: &mut Rng, object: bool) -> String {
    let n = r.below(3);
    match r.below(if object { 9 } else { 3 }) {
        0 | 1 => format!("<http://e/{n}>"),
        2 => r.pick(&["<http://e/é漢😀>", "<>", "<a\"b<c>"]).to_string(),
        3 => format!("\"text {n}\""),
        4 => r
            .pick(&["\"\"", "\"é 漢 \t😀\"", "\"a . b\"", "\"<x> .\"", "\"'\""])
            .to_string(),
        5 => format!("\"{n}\"^^<http://www.w3.org/2001/XMLSchema#integer>"),
        6 => r
            .pick(&["\"x\"@en", "\"x\"@en-US", "\"x\"@e1", "\"x\"@", "\"x\"@1"])
            .to_string(),
        7 => r
            .pick(&[
                "\"a\\\"b\"",
                "\"\"\"long\nstring\"\"\"",
                "\"x\"^^xsd:int",
                "'q'",
            ])
            .to_string(),
        _ => r
            .pick(&[
                "_:b",
                "4.5",
                "true",
                "p:n",
                "[]",
                "\"x\"^<y>",
                "\"raw\nbreak\"",
            ])
            .to_string(),
    }
}

fn line(r: &mut Rng, trig: bool) -> String {
    let n = r.below(3);
    match r.below(30) {
        20.. => format!("<http://e/{n}> <http://e/p> \"plain é {n}\"@en .\n"),
        0 => "# a comment <a> <b> <c> .\n".to_string(),
        1 => r
            .pick(&[
                "@prefix p: <http://p/> .\n",
                "PREFIX p: <http://p/>\n",
                "@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .\r\n",
            ])
            .to_string(),
        2 if r.chance(30) => "@base <http://base/dir/> .\n".to_string(),
        3 => r
            .pick(&["\n", "\r\n", "  \n\n", "\r", "\u{b}\n"])
            .to_string(),
        4 if trig => r
            .pick(&[
                "<http://g> {\n",
                "}\n",
                "{ <a> <b> <c> . }\n",
                "GRAPH <g> {",
            ])
            .to_string(),
        _ => {
            let mut s = String::new();
            for part in 0..3 {
                s.push_str(&plain_term(r, part == 2));
                s.push_str(r.pick(&[" ", " ", " ", "\t", "", "  \t", "\u{a0}"]));
            }
            s.push_str(r.pick(&[".", ".", ".", ".", ".", "", ";", ", <o> .", ".5"]));
            s.push_str(r.pick(&["\n", "\n", "\n", "\r\n", " ", "", " # note\n", " \t\n\n"]));
            s
        }
    }
}

fn document(r: &mut Rng, trig: bool) -> Vec<u8> {
    let mut doc = String::new();
    for _ in 0..1 + r.below(12) {
        doc.push_str(&line(r, trig));
    }
    let mut doc = doc.into_bytes();
    // Damage it: a byte replaced, inserted or dropped here and there.
    const BYTES: &[u8] = b"<>\".\\\n\r\t @^;,#0a{}'\x00\x0b\x0c\x7f\x80\xc2\xe6\xff";
    if r.chance(50) {
        for _ in 0..1 + r.below(4) {
            let at = r.below(doc.len());
            let b = BYTES[r.below(BYTES.len())];
            match r.below(3) {
                0 => doc[at] = b,
                1 => doc.insert(at, b),
                _ if doc.len() > 1 => {
                    doc.remove(at);
                }
                _ => {}
            }
        }
    }
    doc
}

#[test]
fn the_shortcut_reads_what_the_general_reader_reads() {
    let (mut statements, mut taken, mut errors) = (0, 0, 0);
    for seed in 1..=4000u64 {
        let mut r = Rng(seed * 7919);
        let trig = r.chance(30);
        let doc = document(&mut r, trig);
        for tolerant in [false, true] {
            let max_token = if r.chance(20) {
                1 + r.below(40)
            } else {
                usize::MAX
            };
            let mode = Mode {
                trig,
                tolerant,
                max_token,
            };
            let window = 1 + r.below(64);
            let cuts = r.next();
            let text = String::from_utf8_lossy(&doc);
            // The same splits for both (where an invalid UTF-8 sequence is
            // split can show in the text an error quotes).
            for split in 0..3 {
                let read = |plain| match split {
                    0 => read(&*doc, mode, plain),
                    1 => read(cut(&doc, &mut Rng(cuts | 1), 6), mode, plain),
                    _ => read(trickle_bytes(&doc, seed, window), mode, plain),
                };
                let (events, result, _) = read(false);
                let (got, got_result, n) = read(true);
                assert_eq!(got, events, "seed {seed}, split {split}, {mode:?}\n{text}");
                assert_eq!(
                    got_result, result,
                    "seed {seed}, split {split}, {mode:?}\n{text}"
                );
                taken += n;
                for e in &events {
                    match e {
                        Event::Statement(..) => statements += 1,
                        Event::Error(_) => errors += 1,
                    }
                }
            }
        }
    }
    // The documents are what they are meant to be: many of the statements are
    // plain, many are not, and there are errors.
    assert!(
        statements > 30_000 && errors > 3_000,
        "{statements} {errors}"
    );
    assert!(taken > statements / 5, "{taken} of {statements}");
}

/// A reader that fails once, after `ok` bytes, and then goes on (`resume`)
/// or reports the end of the input as if nothing had happened.
struct FailsOnce<'a> {
    data: &'a [u8],
    ok: usize,
    kind: Option<io::ErrorKind>,
    resume: bool,
}

impl Read for FailsOnce<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.ok == 0 {
            if let Some(kind) = self.kind.take() {
                if !self.resume {
                    self.data = &[];
                }
                return Err(io::Error::new(kind, "the device went away"));
            }
        }
        let most = if self.kind.is_some() {
            self.ok
        } else {
            self.data.len()
        };
        let n = most.min(buf.len()).min(self.data.len());
        buf[..n].copy_from_slice(&self.data[..n]);
        self.data = &self.data[n..];
        self.ok = self.ok.saturating_sub(n);
        Ok(n)
    }
}

#[test]
fn a_read_error_at_any_offset_ends_the_parse_with_that_error() {
    let doc = "<http://e/s> <http://e/p> \"é\"@en .\n\
               \n  <http://e/s> <http://e/p> <http://e/漢> .\r\n\
               <http://e/s> <http://e/p> <http://e/o> .\u{a0}\n\
               @prefix p: <http://p/> .\n\
               p:s <http://e/p> \"1\"^^<http://e/t> .\n\
               <http://e/s> <http://e/p> \"last\" ."
        .as_bytes();
    let (whole, end, _) = read(doc, STRICT, false);
    assert!(end.is_ok() && whole.len() == 5);
    for ok in 0..=doc.len() {
        for window in [1, 7, 48, DEFAULT_WINDOW] {
            for resume in [false, true] {
                let reader = |kind| {
                    BufReader::with_capacity(
                        window,
                        FailsOnce {
                            data: doc,
                            ok,
                            kind: Some(kind),
                            resume,
                        },
                    )
                };
                for mode in [STRICT, TOLERANT] {
                    let (events, result, _) = read(reader(io::ErrorKind::Other), mode, false);
                    let (got, got_result, _) = read(reader(io::ErrorKind::Other), mode, true);
                    let at = format!("{ok} bytes, window {window}, resume {resume}, {mode:?}");
                    assert_eq!(got, events, "{at}");
                    assert_eq!(got_result, result, "{at}");
                    let error = got_result.expect_err(&at);
                    assert!(error.contains("the device went away"), "{at}: {error}");
                    assert!(got.len() <= whole.len(), "{at}");
                    assert_eq!(got[..], whole[..got.len()], "{at}");
                }
                if resume {
                    // An interrupted read is not an error: it is repeated.
                    let (got, result, _) = read(reader(io::ErrorKind::Interrupted), STRICT, true);
                    assert_eq!((got.as_slice(), result), (whole.as_slice(), Ok(())));
                }
            }
        }
    }
}

#[test]
fn an_error_after_plain_statements_names_its_own_line() {
    let ok = "<http://e/s> <http://e/p> <http://e/o> .\n";
    for (bad, line, message) in [
        (
            "<http://e/s> <http://e/p> .\n",
            4,
            "invalid numeric literal",
        ),
        (
            "<http://e/s> <http://e/p> \"open .\n",
            4,
            "closing quote missing",
        ),
        ("<http://e/s> <http://e/p> <http://e/o>", 4, "expected '.'"),
        (
            "\r\n\n <http://e/s> <http://e/p> \"x\"@1 .\n",
            6,
            "invalid language tag",
        ),
        ("<http://e/s> <http://e/p> \"x\\q\" .", 4, "invalid escape"),
        (
            "<http://e/s>\n<http://e/p>\n <o> <x> .\n",
            6,
            "expected '.'",
        ),
    ] {
        let doc = format!("{ok}{ok}{ok}{bad}");
        for mode in [STRICT, TOLERANT] {
            assert_eq!(same(doc.as_bytes(), mode), 3, "{doc}");
            let (events, _, _) = read(doc.as_bytes(), mode, true);
            let Some(Event::Error(e)) = events.get(3) else {
                panic!("no error: {events:?}");
            };
            assert_eq!(e.line, line, "{doc}");
            assert!(e.message.contains(message), "{doc}: {}", e.message);
        }
        // A tolerant reader is back on the short way after the error (once
        // it has read again what a string without its end had swallowed).
        let doc = format!("{ok}{bad}\n{ok}{ok}");
        let taken = if bad.contains("open") { 1 } else { 2 };
        assert!(same(doc.as_bytes(), TOLERANT) >= taken, "{doc}");
    }
}

/// The lines of the statements, and how many took the shortcut.
fn taken_lines(doc: &str, window: usize) -> (Vec<usize>, usize) {
    let reader = BufReader::with_capacity(window, doc.as_bytes());
    let (events, result, taken) = read(reader, STRICT, true);
    result.unwrap();
    let lines = events
        .iter()
        .map(|e| match e {
            Event::Statement(line, quads) => {
                assert_eq!(quads.len(), 1);
                *line
            }
            Event::Error(e) => panic!("{e:?}"),
        })
        .collect();
    (lines, taken)
}

#[test]
fn every_plain_statement_the_window_holds_takes_the_shortcut() {
    let n = 5000;
    let statement = |i: usize| match i % 4 {
        0 => format!("<http://e/s{i}> <http://e/p> <http://e/o{i}> ."),
        1 => format!("<http://e/s{i}>\t<http://e/p>\t\"text {i} é\" ."),
        2 => format!("<http://e/s{i}> <http://e/p> \"{i}\"^^<http://e/int> ."),
        _ => format!("<http://e/s{i}> <http://e/p> \"text {i}\"@en-GB ."),
    };
    for (between, per_line) in [("\n", 1), ("\r\n", 1), ("\n \n", 2), (" ", 0)] {
        let doc: String = (0..n).map(|i| statement(i) + between).collect();
        let (lines, taken) = taken_lines(&doc, DEFAULT_WINDOW);
        let want: Vec<usize> = (0..n).map(|i| 1 + i * per_line).collect();
        assert_eq!(lines, want);
        // One statement for each place where the window ends goes the long
        // way. That holds for a document that is one line, too: the shortcut
        // does not look for line ends.
        let windows = doc.len() / DEFAULT_WINDOW;
        assert!(windows >= 2);
        assert!(taken >= n - windows, "{between:?}: {taken} of {n}");
        // A reader over the document itself has it all in its window.
        assert_eq!(same(doc.as_bytes(), STRICT), n);
    }
}

/// A document with nothing for the shortcut is not looked at twice
/// throughout: the tries become rare. One whose plain statements come late,
/// or among others, still gets them.
#[test]
fn a_document_without_plain_statements_is_seldom_tried() {
    let counts = |doc: &str| {
        let mut sink = Recorder {
            events: Vec::new(),
            line: 0,
            tolerant: false,
            max_token: usize::MAX,
        };
        let (result, counts) = parse_reader_counted(doc.as_bytes(), false, true, &mut sink);
        result.unwrap();
        same(doc.as_bytes(), STRICT);
        counts
    };
    let n = 6400;
    let list = "<http://e/s> <http://e/p> <http://e/o> ; <http://e/q> \"x\" .\n";
    let plain = "<http://e/s> <http://e/p> <http://e/o> .\n";
    let [taken, tried] = counts(&list.repeat(n));
    assert!(taken == 0 && tried < n / 64 + 10, "{tried} tries");
    let [taken, _] = counts(&(list.repeat(n) + &plain.repeat(n)));
    assert!(taken >= n - 64, "{taken} of {n}");
    // One statement in five plain, in a regular order: each is taken (and the
    // end of the document is tried).
    let [taken, tried] = counts(&(list.repeat(4) + plain).repeat(n / 5));
    assert_eq!((taken, tried), (n / 5, n + 1));
    // One in two or three, in a random order: nearly all of them.
    for one_in in [2, 3] {
        let mut r = Rng(0x5EED);
        let mut there = 0;
        let doc: String = (0..n)
            .map(|_| {
                let is_plain = r.below(one_in) == 0;
                there += usize::from(is_plain);
                if is_plain {
                    plain
                } else {
                    list
                }
            })
            .collect();
        let [taken, _] = counts(&doc);
        assert!(taken > there * 9 / 10, "{taken} of {there}");
    }
}

#[test]
fn what_the_shortcut_leaves_to_the_general_reader() {
    // Read by the general reader, valid or not: the shortcut takes nothing.
    for doc in [
        "<http://e/s> <http://e/p> <http://e/o> ",
        "<http://e/s> <http://e/p> <http://e/o> .",
        "<http://e/s> <http://e/p> \"x\" .5",
        "<http://e/s> <http://e/p> \"x\" .\u{a0}\n",
        "<http://e/s> <http://e/p> \"x\\n\" .\n",
        "<http://e/s> <http://e/p> \"\"\"x\"\"\" .\n",
        "<http://e/s> <http://e/p> \"a\nb\" .\n",
        "<http://e/s> <http://e/p> \"x\"@1 .\n",
        "<http://e/s> <http://e/p> \"x\"^<y> .\n",
        "<http://e/s> <http://e/\\u0070> <http://e/o> .\n",
        "<http://e/s>\u{a0}<http://e/p> <http://e/o> .\n",
        "\u{b}<http://e/s> <http://e/p> <http://e/o> .\n",
        "<http://e/s> <http://e/p> <http://e/o>\u{c}.\n",
        "<http://e/s> <http://e/p> <http://e/o> , <http://e/q> .\n",
        "<http://e/s> <http://e/p> <http://e/o> ; <http://e/q> <x> .\n",
        "<http://e/s>\n<http://e/p> <http://e/o> .\n",
        "<http://e/s> a <http://e/o> .\n",
        "_:b <http://e/p> <http://e/o> .\n",
        "@base <http://b/> . <s> <p> <o> .\n",
    ] {
        for mode in [STRICT, TOLERANT] {
            assert_eq!(same(doc.as_bytes(), mode), 0, "{doc:?}");
        }
    }
    let latin1 = b"<http://e/s> <http://e/p> \"\xe9\" .\n";
    assert_eq!(same(latin1, TOLERANT), 0);
    // A statement longer than the most one token may take, whatever its
    // tokens are.
    let doc = b"<http://e/s> <http://e/p> <http://e/o> .\n";
    for (max_token, taken) in [(10, 0), (39, 0), (doc.len(), 1)] {
        let mode = Mode {
            max_token,
            ..TOLERANT
        };
        assert_eq!(same(doc, mode), taken, "{max_token}");
    }
    // TriG: only outside graph blocks.
    let trig = Mode {
        trig: true,
        ..STRICT
    };
    // (The general reader has looked at the characters after the `}` for a
    // `.`, so the statement there is its own.)
    let doc = "<a> <b> <c> .\n<g> { <a> <b> <c> .\n <a> <b> <d> . }\n\
               <a> <b> <e> .\n<a> <b> <f> .\n<a> <b> <g> .\n<a> <b> <h> .\n";
    assert_eq!(same(doc.as_bytes(), trig), 4);
}
