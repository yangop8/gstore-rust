//! Tests of one variable that are decided on the dictionary's string of the
//! term it is bound to: comparisons with a constant, `IN` over constants, and
//! the text functions `CONTAINS`, `STRSTARTS`, `STRENDS` and `REGEX` with
//! constants.
//!
//! The evaluator reads a term as a [`Value`] with a text of its own, looks
//! functions up by name, and reads the constants again for each solution. A
//! FILTER over a whole predicate spends nearly all its time there and little
//! on what was asked. Here the constants are read once, and the text is the
//! slice of the dictionary key that holds it.
//!
//! # Same answers
//!
//! A test holds exactly when the evaluator finds the expression true: false
//! and an error are the same here, so it stands for a FILTER conjunct, or an
//! operand of the `&&` and `||` a conjunct is made of, and never for the
//! operand of a `!`. (`NOT IN` is a test of its own, and so is the `!` of a text
//! function: that a term has no such text is no error of the constants, so it
//! can be told from a text that is not found.)
//!
//! What a text function sees of a term is
//!
//! * for `?v` a string literal's text, with or without a language tag or
//!   `xsd:string`: an IRI, a blank node, a number or another typed literal is
//!   an error (`string_literal`);
//! * for `STR(?v)` the term's own lexical form, of any term;
//! * under `LCASE` and `UCASE` that text in the other case: of ASCII text
//!   folded in a buffer that is kept, of other text as the evaluator does it
//!   (a letter may have another length then).
//!
//! A key whose text is written with an escape does not hold it as a slice: the
//! term is parsed. The needle, the pattern and its flags are simple literals
//! (or `xsd:string`, the same); a pattern or flags that are invalid, and a
//! needle with a language tag, are left to the evaluator. A constant is any
//! expression without variables that is no error.
//!
//! # Texts that are not read
//!
//! An out-of-core dictionary may know of a text it has read before that it does
//! not hold what a test looks for ([`TextSieve`]). So a test of one variable says
//! what a text must hold for it to be true ([`TermTests::sieve`]): the needle, or
//! what is to be read off a pattern ([`pattern_sieve`]).

use std::cell::{Cell, OnceCell, RefCell};
use std::ops::Deref;
use std::rc::Rc;

use memchr::memmem::Finder;

use super::*;
use crate::dict::TextSieve;
use crate::model::term::KeyParts;
use crate::query::value::{datetime_instant, LiteralKind};
use crate::query::xpath_regex::Compiled;

/// Tests of the terms that variables are bound to, each of another variable:
/// what a FILTER conjunct is, being true exactly when one of them holds.
pub(super) struct TermTests {
    /// By the slot of the variable.
    tests: Vec<(usize, TermTest)>,
    /// See [`TermTests::sieve`].
    sieve: Option<TextSieve>,
    /// See [`TermTests::admitted`].
    admitted: Cell<u32>,
    /// How often they were asked; added to [`EvalStats::term_checks`] at the
    /// end.
    asked: Cell<u64>,
    stats: Rc<Cell<EvalStats>>,
}

impl TermTests {
    /// Whether one of them holds on a solution, `key` giving the dictionary key
    /// of the term it binds a slot to.
    #[inline]
    pub(super) fn hold<K: Deref<Target = str>>(&self, key: impl Fn(usize) -> Option<K>) -> bool {
        self.asked.set(self.asked.get() + 1);
        let mut tests = self.tests.iter();
        tests.any(|(v, test)| key(*v).is_some_and(|key| test.holds(&Read::of(&key))))
    }

    /// The slot of the variable, if they are of one.
    pub(super) fn slot(&self) -> Option<usize> {
        match self.tests.as_slice() {
            [(v, _)] => Some(*v),
            _ => None,
        }
    }

    /// What the text of a term must hold for them to hold, if they are of one
    /// variable and that is known. (The text is the term's lexical form.)
    pub(super) fn sieve(&self) -> Option<&TextSieve> {
        self.sieve.as_ref()
    }

    /// Of how many texts, asked for one after the other, the
    /// [sieve](Self::sieve) told nothing since it last did.
    pub(super) fn admitted(&self) -> &Cell<u32> {
        &self.admitted
    }

    /// [`hold`](Self::hold) for the term with this dictionary key, of tests of
    /// one variable.
    #[inline]
    pub(super) fn hold_for(&self, key: &str) -> bool {
        self.hold(|_| Some(key))
    }

    /// They were asked of `n` terms more, and the [sieve](Self::sieve) said no.
    pub(super) fn note_spared(&self, n: u64) {
        self.asked.set(self.asked.get() + n);
    }

    /// Whether they look for something in texts, which few of many are likely to
    /// have: a text function is among them, and none with a `!`, which most texts
    /// pass.
    pub(super) fn look_for_text(&self) -> bool {
        let (mut some, mut negated) = (false, false);
        for (_, test) in &self.tests {
            test.for_each_text(&mut |text| {
                some = true;
                negated |= text.negated;
            });
        }
        some && !negated
    }

    /// Whether they are comparisons with a few numbers, more than one and no
    /// other test: where the value of a term was read before, and kept, it is
    /// compared with so few in the time the key takes to be read again.
    pub(super) fn few_numbers(&self) -> bool {
        let one = matches!(self.tests.as_slice(), [(_, TermTest::Compare { .. })]);
        let mut numbers = self.tests.iter().map(|(_, test)| test.numbers());
        let sum = numbers.try_fold(0, |sum: usize, n| Some(sum + n?));
        !one && sum.is_some_and(|n| n <= FEW_NUMBERS)
    }
}

/// See [`TermTests::few_numbers`].
const FEW_NUMBERS: usize = 4;

/// The dictionary key of a term, and the value it stands for once a test asks
/// for it.
struct Read<'k> {
    key: &'k str,
    value: OnceCell<Option<Value>>,
}

impl<'k> Read<'k> {
    fn of(key: &'k str) -> Read<'k> {
        let value = OnceCell::new();
        Read { key, value }
    }

    fn value(&self) -> Option<&Value> {
        let read = || Value::from_dict_key(self.key);
        self.value.get_or_init(read).as_ref()
    }
}

impl Drop for TermTests {
    fn drop(&mut self) {
        let mut stats = self.stats.get();
        stats.term_checks += self.asked.get();
        self.stats.set(stats);
    }
}

/// A test of a term by its dictionary key (see the [module docs](self)).
enum TermTest {
    /// `term op value`, or `value op term`.
    Compare {
        op: CompareOp,
        value: Value,
        value_first: bool,
    },
    Text(TextTest),
    Members(Members),
    /// One of them holds (`||`).
    Any(Vec<TermTest>),
    /// All of them hold (`&&`).
    All(Vec<TermTest>),
}

impl TermTest {
    /// Whether the test holds for `term`.
    fn holds(&self, term: &Read<'_>) -> bool {
        match self {
            TermTest::Compare {
                op,
                value,
                value_first,
            } => match (value, KeyParts::of(term.key)) {
                (Value::Str { value: text, .. }, Some(key)) if orders(*op) => {
                    let order = string_text(key).map(|x| x.cmp(text));
                    let order = order.map(|o| if *value_first { o.reverse() } else { o });
                    order.is_some_and(|order| match op {
                        CompareOp::Lt => order.is_lt(),
                        CompareOp::Le => order.is_le(),
                        CompareOp::Gt => order.is_gt(),
                        CompareOp::Ge => order.is_ge(),
                        CompareOp::Eq | CompareOp::Ne => false,
                    })
                }
                _ => term.value().is_some_and(|x| {
                    let (l, r) = if *value_first { (value, x) } else { (x, value) };
                    compare_values(*op, l, r) == Some(true)
                }),
            },
            TermTest::Text(test) => test.holds(term.key),
            TermTest::Members(list) => list.holds(term),
            TermTest::Any(tests) => tests.iter().any(|t| t.holds(term)),
            TermTest::All(tests) => tests.iter().all(|t| t.holds(term)),
        }
    }

    /// What the text of a term must hold for the test to hold, if that is known.
    fn sieve(&self) -> Option<TextSieve> {
        match self {
            TermTest::Text(test) => test.sieve.clone(),
            TermTest::Any(tests) => {
                let mut sieves = tests.iter().map(TermTest::sieve);
                let first = sieves.next()??;
                sieves.try_fold(first, |all, sieve| all.or(sieve?))
            }
            TermTest::All(tests) => {
                let sieves = tests.iter().filter_map(TermTest::sieve);
                sieves.reduce(|all, sieve| all.and(&sieve))
            }
            TermTest::Compare { .. } | TermTest::Members(_) => None,
        }
    }

    fn for_each_text(&self, f: &mut dyn FnMut(&TextTest)) {
        match self {
            TermTest::Text(test) => f(test),
            TermTest::Compare { .. } | TermTest::Members(_) => {}
            TermTest::Any(tests) | TermTest::All(tests) => {
                tests.iter().for_each(|test| test.for_each_text(f));
            }
        }
    }

    /// How many constants the term is compared with, if they are all numbers,
    /// booleans or instants.
    fn numbers(&self) -> Option<usize> {
        match self {
            TermTest::Text(_) => None,
            TermTest::Compare { value, .. } => value.equal_terms().is_none().then_some(1),
            TermTest::Members(list) => list.numbers(),
            TermTest::Any(tests) | TermTest::All(tests) => {
                let mut numbers = tests.iter().map(TermTest::numbers);
                numbers.try_fold(0, |sum, n| Some(sum + n?))
            }
        }
    }
}

/// Whether `op` is `<` or one of its like. Of two strings it compares the texts,
/// whatever their language tags ([`Value::sparql_cmp`]), and a string with
/// nothing else.
fn orders(op: CompareOp) -> bool {
    !matches!(op, CompareOp::Eq | CompareOp::Ne)
}

/// The text of a term that is a string, with a language tag or without.
fn string_text(key: KeyParts<'_>) -> Option<&str> {
    match key {
        KeyParts::Literal {
            value, datatype, ..
        } if datatype.is_none_or(|dt| dt == xsd::STRING) => Some(value),
        _ => None,
    }
}

/// A text function of a term with constants.
struct TextTest {
    /// The text is `STR`'s: the lexical form of any term.
    lexical: bool,
    fold: Option<Case>,
    look: Look,
    /// It is not to be found (`!`), in a text there is.
    negated: bool,
    /// What a text must hold for the test to hold.
    sieve: Option<TextSieve>,
    /// ASCII text in the case of `fold`.
    folded: RefCell<String>,
}

/// The case `LCASE` or `UCASE` gives a text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Case {
    Lower,
    Upper,
}

/// What is looked for in a text.
enum Look {
    Contains(Box<Finder<'static>>),
    Starts(String),
    Ends(String),
    Matches(Rc<Compiled>),
}

impl Look {
    fn found_in(&self, text: &str) -> bool {
        match self {
            Look::Contains(needle) => needle.find(text.as_bytes()).is_some(),
            Look::Starts(needle) => text.starts_with(needle),
            Look::Ends(needle) => text.ends_with(needle),
            Look::Matches(pattern) => pattern.re.is_match(text),
        }
    }
}

impl TextTest {
    fn holds(&self, key: &str) -> bool {
        match KeyParts::of(key) {
            Some(KeyParts::Literal {
                value, datatype, ..
            }) => {
                let string = datatype.is_none_or(|dt| dt == xsd::STRING);
                (string || self.lexical) && self.text_holds(value)
            }
            Some(KeyParts::Iri(text) | KeyParts::Blank(text)) => {
                self.lexical && self.text_holds(text)
            }
            None if self.lexical => key_term(key).is_some_and(|t| match t {
                Term::Literal { value, .. } => self.text_holds(&value),
                Term::Iri(text) | Term::Blank(text) => self.text_holds(&text),
            }),
            None => matches!(
                Value::from_dict_key(key),
                Some(Value::Str { value, .. }) if self.text_holds(&value)
            ),
        }
    }

    fn text_holds(&self, text: &str) -> bool {
        self.found_in(text) != self.negated
    }

    fn found_in(&self, text: &str) -> bool {
        let Some(case) = self.fold else {
            return self.look.found_in(text);
        };
        if !text.is_ascii() {
            return self.look.found_in(&match case {
                Case::Lower => text.to_lowercase(),
                Case::Upper => text.to_uppercase(),
            });
        }
        let mut folded = self.folded.borrow_mut();
        folded.clear();
        folded.push_str(text);
        match case {
            Case::Lower => folded.make_ascii_lowercase(),
            Case::Upper => folded.make_ascii_uppercase(),
        }
        self.look.found_in(&folded)
    }
}

/// `term IN (…)`, or `term NOT IN (…)`, of constants: a look-up in place of a
/// pass over the list, which may hold thousands of them.
///
/// `IN` holds when `=` ([`Value::sparql_eq`]) does for one of the constants.
/// `NOT IN` holds when it is false for all of them, none a type error.
struct Members {
    negated: bool,
    /// The dictionary keys of the terms the other constants are equal to: all
    /// but numbers, booleans and instants are equal to a term or two.
    terms: HashSet<String>,
    /// The integers, ascending, and the other numbers, ascending by how they
    /// [appear](apparent). Each with that.
    integers: Vec<(f64, Value)>,
    numbers: Vec<(f64, Value)>,
    /// The instants of the `xsd:dateTime`s and `xsd:date`s, ascending.
    instants: Vec<f64>,
    /// Whether `false`, and `true`, is a constant.
    booleans: [bool; 2],
    /// The kinds of literals among the constants, each once.
    kinds: Vec<LiteralKind>,
}

impl Members {
    fn new(constants: Vec<Value>, negated: bool) -> Members {
        let mut list = Members {
            negated,
            terms: HashSet::new(),
            integers: Vec::new(),
            numbers: Vec::new(),
            instants: Vec::new(),
            booleans: [false; 2],
            kinds: Vec::new(),
        };
        for c in constants {
            if let Some(kind) = c.literal_kind() {
                if !list.kinds.contains(&kind) {
                    list.kinds.push(kind);
                }
            }
            if let Some(terms) = c.equal_terms() {
                list.terms.extend(terms.iter().map(Term::dict_key));
            } else if let Value::Bool(b) = c {
                list.booleans[usize::from(b)] = true;
            } else if let Some(at) = datetime_instant(&c) {
                list.instants.push(at);
            } else if let Some(x) = c.as_f64().filter(|x| !x.is_nan()) {
                match c.as_i128() {
                    Some(_) => list.integers.push((apparent(x), c)),
                    None => list.numbers.push((apparent(x), c)),
                }
            }
        }
        list.integers.sort_by_key(|(_, c)| c.as_i128());
        list.numbers.sort_by(|(a, _), (b, _)| a.total_cmp(b));
        list.instants.sort_by(f64::total_cmp);
        list
    }

    /// How many constants there are, if none is equal to certain terms only.
    fn numbers(&self) -> Option<usize> {
        let sorted = self.integers.len() + self.numbers.len() + self.instants.len();
        let booleans = self.booleans.iter().filter(|&&b| b).count();
        self.terms.is_empty().then_some(sorted + booleans)
    }

    /// Whether the expression is true for `term`.
    fn holds(&self, term: &Read<'_>) -> bool {
        if !self.terms.is_empty() && self.terms.contains(term.key) {
            return !self.negated;
        }
        let Some(x) = term.value() else {
            return false;
        };
        if self.has_value(x) {
            return !self.negated;
        }
        self.negated
            && x.literal_kind().is_none_or(|kind| {
                let mut kinds = self.kinds.iter();
                kinds.all(|&k| k == kind && k != LiteralKind::Other)
            })
    }

    /// Whether `x` is equal to a number, a boolean or an instant of the list.
    fn has_value(&self, x: &Value) -> bool {
        if let Value::Bool(b) = x {
            return self.booleans[usize::from(*b)];
        }
        let Some(near) = x.as_f64().map(apparent) else {
            return datetime_instant(x).is_some_and(|at| {
                let i = self.instants.partition_point(|&t| t < at);
                self.instants.get(i) == Some(&at)
            });
        };
        let among = |list: &[(f64, Value)]| {
            let off = near.abs() * NEAR + f64::from(f32::MIN_POSITIVE);
            let from = list.partition_point(|&(c, _)| c < near - off);
            let mut close = list[from..].iter().take_while(|&&(c, _)| c <= near + off);
            close.any(|(_, c)| x.sparql_eq(c) == Some(true))
        };
        let exact = x.as_i128();
        let equal = if exact.is_some() {
            let at = self.integers.partition_point(|(_, c)| c.as_i128() < exact);
            let next = self.integers.get(at);
            next.is_some_and(|(_, c)| c.as_i128() == exact)
        } else {
            among(&self.integers)
        };
        equal || among(&self.numbers)
    }
}

/// How far apart two equal numbers may [appear](apparent), relative to them:
/// `=` compares a float with a number of another type at single precision,
/// which is some 1.2e-7 of it.
const NEAR: f64 = 1e-6;

/// Where a number is sought in a list. Numbers `=` finds equal appear within
/// [`NEAR`] of each other, or next to zero: none beyond the largest float,
/// because it may be equal to an infinite one.
fn apparent(x: f64) -> f64 {
    x.clamp(-f64::from(f32::MAX), f64::from(f32::MAX))
}

impl<S: TripleSource> Evaluator<'_, S> {
    /// The tests that `e`, a pushed FILTER conjunct over solutions of
    /// `layout`, is; `None` when a part of it is none of this module's.
    pub(super) fn term_tests(&self, e: &Expr, layout: &VarLayout) -> Option<TermTests> {
        let tests = self.tests_of(e, layout)?;
        let sieve = match tests.as_slice() {
            [(_, test)] => test.sieve(),
            _ => None,
        };
        Some(TermTests {
            tests,
            sieve,
            admitted: Cell::new(0),
            asked: Cell::new(0),
            stats: Rc::clone(&self.stats),
        })
    }

    /// The tests, each of another variable, one of which holds when `e` does.
    fn tests_of(&self, e: &Expr, layout: &VarLayout) -> Option<Vec<(usize, TermTest)>> {
        let Expr::Or(a, b) = e else {
            return Some(vec![self.term_test(e, layout)?]);
        };
        let mut tests = self.tests_of(a, layout)?;
        for (v, test) in self.tests_of(b, layout)? {
            match tests.iter_mut().find(|(w, _)| *w == v) {
                Some((_, TermTest::Any(more))) => more.push(test),
                Some((_, one)) => {
                    let first = std::mem::replace(one, TermTest::Any(Vec::new()));
                    *one = TermTest::Any(vec![first, test]);
                }
                None => tests.push((v, test)),
            }
        }
        Some(tests)
    }

    /// The one variable that `e` tests, and the test.
    fn term_test(&self, e: &Expr, layout: &VarLayout) -> Option<(usize, TermTest)> {
        match e {
            Expr::Compare(op, a, b) => {
                let value_first = term_slot(a, layout).is_none();
                let (var, value) = if value_first { (b, a) } else { (a, b) };
                let var = term_slot(var, layout)?;
                let test = TermTest::Compare {
                    op: *op,
                    value: self.constant(value, layout)?,
                    value_first,
                };
                Some((var, test))
            }
            Expr::Builtin(name, args) => {
                let (var, test) = self.text_test(name, args, layout)?;
                Some((var, TermTest::Text(test)))
            }
            Expr::Not(e) => {
                let Expr::Builtin(name, args) = e.as_ref() else {
                    return None;
                };
                let (var, test) = self.text_test(name, args, layout)?;
                let test = TextTest {
                    negated: true,
                    sieve: None,
                    ..test
                };
                Some((var, TermTest::Text(test)))
            }
            Expr::In {
                expr,
                list,
                negated,
            } => {
                let var = term_slot(expr, layout)?;
                let list = list.iter().map(|e| self.constant(e, layout));
                let list = Members::new(list.collect::<Option<Vec<Value>>>()?, *negated);
                Some((var, TermTest::Members(list)))
            }
            Expr::And(a, b) => {
                let (v, a) = self.term_test(a, layout)?;
                let (w, b) = self.term_test(b, layout)?;
                (v == w).then(|| (v, TermTest::All(vec![a, b])))
            }
            Expr::Or(..) => {
                let mut tests = self.tests_of(e, layout)?;
                tests.pop().filter(|_| tests.is_empty())
            }
            _ => None,
        }
    }

    /// [`term_test`](Self::term_test) of the built-in `name`.
    fn text_test(
        &self,
        name: &str,
        args: &[Expr],
        layout: &VarLayout,
    ) -> Option<(usize, TextTest)> {
        let (x, args) = args.split_first()?;
        let (x, fold) = match x {
            Expr::Builtin(f, x) if f == "LCASE" => (single(x)?, Some(Case::Lower)),
            Expr::Builtin(f, x) if f == "UCASE" => (single(x)?, Some(Case::Upper)),
            _ => (x, None),
        };
        let (x, lexical) = match x {
            Expr::Builtin(f, x) if f == "STR" => (single(x)?, true),
            _ => (x, false),
        };
        let var = term_slot(x, layout)?;
        let text = |e: &Expr| simple_literal(self.constant(e, layout)?);
        let part = |part: &str, start, end| TextSieve::part(part, start, end, fold.is_some());
        let matches = |pattern: String, flags: String| {
            let sieve = pattern_sieve(&pattern, &flags, fold.is_some());
            Some((Look::Matches(self.ctx.regex(&pattern, &flags)?), sieve))
        };
        let (look, sieve) = match (name, args) {
            ("CONTAINS", [needle]) => {
                let needle = text(needle)?;
                let finder = Finder::new(needle.as_bytes()).into_owned();
                (
                    Look::Contains(Box::new(finder)),
                    part(&needle, false, false),
                )
            }
            ("STRSTARTS", [needle]) => {
                let sieve = part(&text(needle)?, true, false);
                (Look::Starts(text(needle)?), sieve)
            }
            ("STRENDS", [needle]) => {
                let sieve = part(&text(needle)?, false, true);
                (Look::Ends(text(needle)?), sieve)
            }
            ("REGEX", [pattern]) => matches(text(pattern)?, String::new())?,
            ("REGEX", [pattern, flags]) => matches(text(pattern)?, text(flags)?)?,
            _ => return None,
        };
        let test = TextTest {
            lexical,
            fold,
            look,
            negated: false,
            sieve,
            folded: RefCell::default(),
        };
        Some((var, test))
    }

    /// The value `e`, part of a pushed conjunct, has whatever the solution: a
    /// constant's, or that of an expression without variables, as `-5` or
    /// `LCASE("Text")` (a pushed conjunct has no effects and no state). `None`
    /// for any other, and for an error.
    pub(super) fn constant(&self, e: &Expr, layout: &VarLayout) -> Option<Value> {
        if let Expr::Const(t) = e {
            return Some(Value::from_term(t));
        }
        let mut constant = true;
        each_expr_var(e, &mut |_| constant = false);
        if !constant {
            return None;
        }
        self.eval_value(e, &Binding::unbound(layout.len()), layout)
    }
}

/// What a text must hold to match `pattern` with these `flags` — in whatever
/// case if `folded` or the flags say so: the characters that the pattern asks for
/// one after the other. `None` when it asks for none, or is more than plain
/// characters, `.`, a `*`, `+` or `?` behind one of these, and a `^` at the start
/// and a `$` at the end.
fn pattern_sieve(pattern: &str, flags: &str, folded: bool) -> Option<TextSieve> {
    if !flags.chars().all(|flag| matches!(flag, 'i' | 'm' | 's')) {
        return None;
    }
    let folded = folded || flags.contains('i');
    // (With `m` they are the start and the end of a line.)
    let whole = !flags.contains('m');
    let (rest, start) = match pattern.strip_prefix('^') {
        Some(rest) => (rest, whole),
        None => (pattern, false),
    };
    let (rest, end) = match rest.strip_suffix('$') {
        Some(rest) => (rest, whole),
        None => (rest, false),
    };
    if rest.contains(['^', '$', '(', ')', '[', ']', '{', '}', '|', '\\']) {
        return None;
    }
    let repeats = |c: char| matches!(c, '*' | '+' | '?');
    let mut sieves = Vec::new();
    // The characters asked for since the last that may be any or any number.
    let (mut run, mut from_start) = (String::new(), start);
    let mut chars = rest.chars().peekable();
    if chars.peek().is_some_and(|&c| repeats(c)) {
        return None;
    }
    while let Some(c) = chars.next() {
        let mut repeated = String::new();
        while let Some(more) = chars.next_if(|&c| repeats(c)) {
            repeated.push(more);
        }
        if c != '.' && (repeated.is_empty() || repeated == "+") {
            run.push(c);
        }
        if c == '.' || !repeated.is_empty() {
            sieves.extend(TextSieve::part(&run, from_start, false, folded));
            run.clear();
            from_start = false;
        }
    }
    sieves.extend(TextSieve::part(&run, from_start, end, folded));
    sieves.into_iter().reduce(|all, sieve| all.and(&sieve))
}

/// The one argument of a call.
fn single(args: &[Expr]) -> Option<&Expr> {
    match args {
        [x] => Some(x),
        _ => None,
    }
}

/// The slot of the variable `e` is, if it holds entity and literal ids.
pub(super) fn term_slot(e: &Expr, layout: &VarLayout) -> Option<usize> {
    match e {
        Expr::Var(name) => layout.index.get(name).copied(),
        _ => None,
    }
    .filter(|&v| !layout.is_pred[v])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dict::text_marks::Mark;
    use crate::query::xpath_regex::compile;

    fn mark(text: &str) -> Mark {
        Mark::of_key(&format!("\"{text}\""))
    }

    /// What is read off a pattern never keeps out a text that matches it.
    #[test]
    fn a_text_that_matches_a_pattern_is_never_sieved_out() {
        let mut state = 11u64;
        let mut below = |n: usize| {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1);
            (state >> 33) as usize % n
        };
        let letters = [
            "a", "b", "R", "s", "\u{e9}", "\u{17f}", " ", "1", "ab", "Ra",
        ];
        let mut pieces = |longest: usize, other: &[&str]| -> String {
            let n = below(longest + 1);
            let of = letters.len() + other.len();
            let pick = |i: usize| letters.get(i).unwrap_or_else(|| &other[i - letters.len()]);
            (0..n).map(|_| *pick(below(of))).collect()
        };
        let special = [
            ".", ".*", ".+", "*", "+", "?", "+?", "*?", "^", "$", "a|b", "[ab]",
        ];
        let (mut matched, mut kept_out, mut unknown) = (0, 0, 0);
        for round in 0..60_000 {
            let mut pattern = pieces(4, &special);
            if round % 3 == 0 {
                pattern.insert(0, '^');
            }
            if round % 5 == 0 {
                pattern.push('$');
            }
            let flags = ["", "i", "m", "s", "im", "x", "q"][round % 7];
            let Some(compiled) = compile(&pattern, flags) else {
                continue;
            };
            let Some(sieve) = pattern_sieve(&pattern, flags, false) else {
                unknown += 1;
                continue;
            };
            for _ in 0..8 {
                let text = pieces(6, &[]);
                let matches = compiled.re.is_match(&text);
                let admits = sieve.admits(mark(&text));
                assert!(admits || !matches, "{pattern:?} ({flags}): {text:?}");
                matched += usize::from(matches);
                kept_out += usize::from(!admits);
            }
        }
        assert!(
            matched > 1000 && kept_out > 10_000 && unknown > 1000,
            "{matched}, {kept_out}, {unknown}"
        );
    }

    /// And it says what it can.
    #[test]
    fn what_a_pattern_asks_for() {
        let admits = |pattern: &str, flags: &str, text: &str| {
            pattern_sieve(pattern, flags, false).map(|sieve| sieve.admits(mark(text)))
        };
        for (pattern, flags, text, answer) in [
            ("river", "", "the river", Some(true)),
            ("river", "", "stone", Some(false)),
            ("^river", "", "the river", Some(false)),
            ("^river", "m", "the river", Some(true)),
            ("river$", "", "rivers", Some(false)),
            ("the.*ver", "", "the river", Some(true)),
            ("the.*ver", "", "the stone", Some(false)),
            ("colou?r", "", "color", Some(true)),
            ("colou?r", "", "coat", Some(false)),
            ("^$", "", "b", Some(false)),
            ("^$", "", "", Some(true)),
            ("river|stone", "", "night", None),
            ("riv\\w+", "", "night", None),
            ("river", "x", "night", None),
            ("river", "q", "night", None),
            ("^.*$", "", "night", None),
            ("r", "", "night", None),
        ] {
            assert_eq!(
                admits(pattern, flags, text),
                answer,
                "{pattern} ({flags}): {text}"
            );
        }
    }
}
