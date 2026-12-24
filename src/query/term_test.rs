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
//! operand of a `!`. (`NOT IN` is a test of its own.)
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

use std::cell::{Cell, OnceCell, RefCell};
use std::ops::Deref;
use std::rc::Rc;

use memchr::memmem::Finder;

use super::*;
use crate::model::term::KeyParts;
use crate::query::value::{datetime_instant, LiteralKind};
use crate::query::xpath_regex::Compiled;

/// Tests of the terms that variables are bound to, each of another variable:
/// what a FILTER conjunct is, being true exactly when one of them holds.
pub(super) struct TermTests {
    /// By the slot of the variable.
    tests: Vec<(usize, TermTest)>,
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

    /// Whether a text function is among them.
    pub(super) fn read_text(&self) -> bool {
        self.tests.iter().any(|(_, test)| test.reads_text())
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
            } => term.value().is_some_and(|x| {
                let (l, r) = if *value_first { (value, x) } else { (x, value) };
                compare_values(*op, l, r) == Some(true)
            }),
            TermTest::Text(test) => test.holds(term.key),
            TermTest::Members(list) => list.holds(term),
            TermTest::Any(tests) => tests.iter().any(|t| t.holds(term)),
            TermTest::All(tests) => tests.iter().all(|t| t.holds(term)),
        }
    }

    fn reads_text(&self) -> bool {
        match self {
            TermTest::Text(_) => true,
            TermTest::Compare { .. } | TermTest::Members(_) => false,
            TermTest::Any(tests) | TermTest::All(tests) => tests.iter().any(TermTest::reads_text),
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

/// A text function of a term with constants.
struct TextTest {
    /// The text is `STR`'s: the lexical form of any term.
    lexical: bool,
    fold: Option<Case>,
    look: Look,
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
        Some(TermTests {
            tests: self.tests_of(e, layout)?,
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
            Expr::Builtin(name, args) => self.text_test(name, args, layout),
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
    ) -> Option<(usize, TermTest)> {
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
        let look = match (name, args) {
            ("CONTAINS", [needle]) => {
                Look::Contains(Box::new(Finder::new(text(needle)?.as_bytes()).into_owned()))
            }
            ("STRSTARTS", [needle]) => Look::Starts(text(needle)?),
            ("STRENDS", [needle]) => Look::Ends(text(needle)?),
            ("REGEX", [pattern]) => Look::Matches(self.ctx.regex(&text(pattern)?, "")?),
            ("REGEX", [pattern, flags]) => {
                Look::Matches(self.ctx.regex(&text(pattern)?, &text(flags)?)?)
            }
            _ => return None,
        };
        let test = TextTest {
            lexical,
            fold,
            look,
            folded: RefCell::default(),
        };
        Some((var, TermTest::Text(test)))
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
