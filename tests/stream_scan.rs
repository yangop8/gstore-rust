//! stream-scan: the lazy scans (`TripleSource::for_each_*`) and the
//! executors that read through them.
//!
//! * Every store's lazy scans — the ones for a reader that will stop early
//!   included — visit exactly the lists of its list methods, in order, and
//!   stop exactly where the visitor breaks: the in-memory
//!   store and backend, the transaction overlay (over memory, over the
//!   on-disk store and over RocksDB), the on-disk store (`DiskStore`,
//!   `DiskSource`, `DiskTriples` cold, warm and in a transaction) and
//!   RocksDB (with `--features rocksdb`: a predicate with long object runs,
//!   short-run ones of at most 2048 triples, and a longer short-run one,
//!   walked by seeks and then read from its POS range; a full scan that
//!   seeks its first subjects, then reads the rest as `iter_all` — each
//!   stopped before, at and after the cut between two subjects' runs). The
//!   on-disk full scan over many small predicates (read together, in
//!   passes) stops before and at the start of every predicate.
//! * Queries answer the same rows in the same order over each store as over
//!   the same store with its lazy scans hidden (the trait's defaults over
//!   the lists: the store as the executors read it before), under the
//!   materializing evaluator and the streaming executor — and the same rows
//!   in the same order under every executor setting.
//! * A cancelled scan of every triple stops at the next poll: after exactly
//!   2048 of 40000 triples (the executors poll after every 1024th triple a
//!   scan hands them).
//! * Early stops read only what they need (work counters, no clocks):
//!   `LIMIT 1` one triple; `ASK { ?s ?p ?o }` and `FILTER EXISTS { ?a ?b ?c }`
//!   none (the store's triple count answers).
//! * That count answers for the dataset the pattern is matched against:
//!   updates with `WITH` / `USING` and `FILTER (NOT) EXISTS { ?s ?p ?o }`,
//!   and a transaction that empties the store, on every layout, with the
//!   streaming executor on and off.

use std::cell::Cell;
use std::collections::BTreeSet;
use std::fmt::Debug;
use std::fs;
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;

use gstore::kvstore::{DiskSource, DiskStore};
use gstore::model::id::{EntityLiteralId, PredId};
use gstore::query::engine::{
    filter_pushdown_on_this_thread, force_streaming_on_this_thread, FilterPushdown,
};
use gstore::query::{DpbMode, Evaluator, QueryResult, TopKOptions};
use gstore::store::read_scope::ReadScope;
use gstore::store::{
    Backend, EarlyReader, IdVisitor, Overlay, PairVisitor, TripleSource, TripleStore, TripleVisitor,
};
use gstore::{Database, DiskQueryMode, GStoreError, IdTriple, OpenOptions};

// ---- helpers -----------------------------------------------------------------

/// SplitMix64.
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
    fn below(&mut self, n: u32) -> u32 {
        (self.next() % u64::from(n)) as u32
    }
}

/// A scratch directory, removed when dropped (also when the test fails).
struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> TempDir {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let p = std::env::temp_dir().join(format!(
            "gstore_stream_scan_{tag}_{}_{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        TempDir(p)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn iri(name: &str) -> String {
    format!("<http://ex/{name}>")
}

/// Subjects of the dense predicate: more than 2048 short runs.
const DENSE: u32 = 2100;
/// Triples per subject of the long predicate: long object runs.
const LONG_RUN: u32 = 800;

/// The test data (N-Triples): 700 random triples over 80 subjects and six
/// predicates (short object runs, at most 2048 triples each), a dense
/// predicate (2100 subjects with one or two objects each, most of them one
/// hub) and a long one (three subjects with 800 objects each).
fn data(seed: u64) -> String {
    let mut rng = Rng(seed);
    let mut out = String::new();
    for _ in 0..700 {
        let s = iri(&format!("s{}", rng.below(80)));
        let p = iri(&format!("p{}", rng.below(6)));
        let o = match rng.below(5) {
            0 => format!("\"v{}\"", rng.below(20)),
            1 => iri("hub"),
            _ => iri(&format!("s{}", rng.below(80))),
        };
        out.push_str(&format!("{s} {p} {o} .\n"));
    }
    for i in 0..DENSE {
        let s = iri(&format!("d{i}"));
        out.push_str(&format!("{s} {} {} .\n", iri("dense"), iri("hub")));
        if i % 7 == 0 {
            out.push_str(&format!(
                "{s} {} {} .\n",
                iri("dense"),
                iri(&format!("s{}", i % 80))
            ));
        }
    }
    for i in 0..3 {
        for j in 0..LONG_RUN {
            out.push_str(&format!(
                "{} {} \"w{j}\" .\n",
                iri(&format!("L{i}")),
                iri("long")
            ));
        }
    }
    out
}

/// `data(seed)` written to `dir`.
fn data_file(dir: &Path, seed: u64) -> PathBuf {
    let p = dir.join("data.nt");
    fs::write(&p, data(seed)).unwrap();
    p
}

/// The stream-mode on-disk database at `dir` (built on first use).
fn open_disk(dir: &Path, data: &Path, mode: DiskQueryMode) -> Database {
    if !Database::is_disk(dir) {
        Database::build_disk(dir, &[data]).unwrap();
    }
    Database::open_with(dir, &OpenOptions::new().with_disk_query_mode(mode)).unwrap()
}

/// `for` over a list with a visitor: the default lazy scan.
fn each<T>(items: Vec<T>, mut f: impl FnMut(T) -> ControlFlow<()>) -> ControlFlow<()> {
    for x in items {
        f(x)?;
    }
    ControlFlow::Continue(())
}

/// A store that counts the triples it hands out — every item of a triple
/// list a list method returns, every item a lazy scan visits — and raises
/// `flag` once `trip` were handed (`0`: never). With `lazy` off its lazy
/// scans are the trait's defaults over its lists: the store as the
/// executors read it before they scanned lazily.
struct Probe<'a, S: ?Sized> {
    inner: &'a S,
    lazy: bool,
    handed: Cell<u64>,
    trip: u64,
    flag: Arc<AtomicBool>,
}

impl<'a, S: TripleSource + ?Sized> Probe<'a, S> {
    fn new(inner: &'a S, lazy: bool) -> Probe<'a, S> {
        Probe {
            inner,
            lazy,
            handed: Cell::new(0),
            trip: 0,
            flag: Arc::new(AtomicBool::new(false)),
        }
    }

    fn hand(&self, n: usize) {
        let before = self.handed.get();
        let after = before + n as u64;
        self.handed.set(after);
        if self.trip > 0 && before < self.trip && after >= self.trip {
            self.flag.store(true, Ordering::SeqCst);
        }
    }

    fn list<T>(&self, v: Vec<T>) -> Vec<T> {
        self.hand(v.len());
        v
    }
}

impl<S: TripleSource + ?Sized> TripleSource for Probe<'_, S> {
    fn exists(&self, s: EntityLiteralId, p: PredId, o: EntityLiteralId) -> bool {
        self.inner.exists(s, p, o)
    }
    fn po_by_s(&self, s: EntityLiteralId) -> Vec<(PredId, EntityLiteralId)> {
        self.list(self.inner.po_by_s(s))
    }
    fn o_by_sp(&self, s: EntityLiteralId, p: PredId) -> Vec<EntityLiteralId> {
        self.list(self.inner.o_by_sp(s, p))
    }
    fn p_by_so(&self, s: EntityLiteralId, o: EntityLiteralId) -> Vec<PredId> {
        self.list(self.inner.p_by_so(s, o))
    }
    fn ps_by_o(&self, o: EntityLiteralId) -> Vec<(PredId, EntityLiteralId)> {
        self.list(self.inner.ps_by_o(o))
    }
    fn s_by_po(&self, p: PredId, o: EntityLiteralId) -> Vec<EntityLiteralId> {
        self.list(self.inner.s_by_po(p, o))
    }
    fn so_by_p(&self, p: PredId) -> Vec<(EntityLiteralId, EntityLiteralId)> {
        self.list(self.inner.so_by_p(p))
    }
    fn subs_by_p(&self, p: PredId) -> Vec<EntityLiteralId> {
        self.inner.subs_by_p(p)
    }
    fn objs_by_p(&self, p: PredId) -> Vec<EntityLiteralId> {
        self.inner.objs_by_p(p)
    }
    fn subject_keys(&self) -> Vec<EntityLiteralId> {
        self.inner.subject_keys()
    }
    fn object_keys(&self) -> Vec<EntityLiteralId> {
        self.inner.object_keys()
    }
    fn triple_count(&self) -> u64 {
        self.inner.triple_count()
    }
    fn distinct_subjects(&self) -> usize {
        self.inner.distinct_subjects()
    }
    fn distinct_objects(&self) -> usize {
        self.inner.distinct_objects()
    }
    fn num_predicates(&self) -> usize {
        self.inner.num_predicates()
    }
    fn pred_card(&self, p: PredId) -> usize {
        self.inner.pred_card(p)
    }
    fn pred_distinct_subj(&self, p: PredId) -> usize {
        self.inner.pred_distinct_subj(p)
    }
    fn pred_distinct_obj(&self, p: PredId) -> usize {
        self.inner.pred_distinct_obj(p)
    }
    fn iter_all(&self) -> Vec<IdTriple> {
        self.list(self.inner.iter_all())
    }

    // The counts as the store answers them (the same plans either way).
    fn count_po_by_s(&self, s: EntityLiteralId) -> u64 {
        self.inner.count_po_by_s(s)
    }
    fn count_o_by_sp(&self, s: EntityLiteralId, p: PredId) -> u64 {
        self.inner.count_o_by_sp(s, p)
    }
    fn count_p_by_so(&self, s: EntityLiteralId, o: EntityLiteralId) -> u64 {
        self.inner.count_p_by_so(s, o)
    }
    fn count_ps_by_o(&self, o: EntityLiteralId) -> u64 {
        self.inner.count_ps_by_o(o)
    }
    fn count_s_by_po(&self, p: PredId, o: EntityLiteralId) -> u64 {
        self.inner.count_s_by_po(p, o)
    }
    fn count_so_by_p(&self, p: PredId) -> u64 {
        self.inner.count_so_by_p(p)
    }
    fn distinct_p_of_s(&self, s: EntityLiteralId) -> u64 {
        self.inner.distinct_p_of_s(s)
    }
    fn distinct_p_of_o(&self, o: EntityLiteralId) -> u64 {
        self.inner.distinct_p_of_o(o)
    }
    fn has_subject(&self, s: EntityLiteralId) -> bool {
        self.inner.has_subject(s)
    }
    fn has_object(&self, o: EntityLiteralId) -> bool {
        self.inner.has_object(o)
    }
    fn has_predicate(&self, p: PredId) -> bool {
        self.inner.has_predicate(p)
    }

    fn for_each_po_by_s(&self, s: EntityLiteralId, f: &mut PairVisitor<'_>) -> ControlFlow<()> {
        if !self.lazy {
            return each(self.po_by_s(s), |(a, b)| f(a, b));
        }
        self.inner.for_each_po_by_s(s, &mut |a, b| {
            self.hand(1);
            f(a, b)
        })
    }
    fn for_each_o_by_sp(
        &self,
        s: EntityLiteralId,
        p: PredId,
        f: &mut IdVisitor<'_>,
    ) -> ControlFlow<()> {
        if !self.lazy {
            return each(self.o_by_sp(s, p), f);
        }
        self.inner.for_each_o_by_sp(s, p, &mut |o| {
            self.hand(1);
            f(o)
        })
    }
    fn for_each_ps_by_o(&self, o: EntityLiteralId, f: &mut PairVisitor<'_>) -> ControlFlow<()> {
        if !self.lazy {
            return each(self.ps_by_o(o), |(a, b)| f(a, b));
        }
        self.inner.for_each_ps_by_o(o, &mut |a, b| {
            self.hand(1);
            f(a, b)
        })
    }
    fn for_each_s_by_po(
        &self,
        p: PredId,
        o: EntityLiteralId,
        f: &mut IdVisitor<'_>,
    ) -> ControlFlow<()> {
        if !self.lazy {
            return each(self.s_by_po(p, o), f);
        }
        self.inner.for_each_s_by_po(p, o, &mut |s| {
            self.hand(1);
            f(s)
        })
    }
    fn for_each_so_by_p(&self, p: PredId, f: &mut PairVisitor<'_>) -> ControlFlow<()> {
        if !self.lazy {
            return each(self.so_by_p(p), |(a, b)| f(a, b));
        }
        self.inner.for_each_so_by_p(p, &mut |a, b| {
            self.hand(1);
            f(a, b)
        })
    }
    fn for_each_triple(&self, f: &mut TripleVisitor<'_>) -> ControlFlow<()> {
        if !self.lazy {
            return each(self.iter_all(), f);
        }
        self.inner.for_each_triple(&mut |t| {
            self.hand(1);
            f(t)
        })
    }
    fn for_each_so_by_p_early(
        &self,
        pred: PredId,
        reader: &EarlyReader<'_>,
        f: &mut PairVisitor<'_>,
    ) -> ControlFlow<()> {
        if !self.lazy {
            return each(self.so_by_p(pred), |(s, o)| f(s, o));
        }
        self.inner
            .for_each_so_by_p_early(pred, reader, &mut |s, o| {
                self.hand(1);
                f(s, o)
            })
    }
    fn for_each_triple_early(
        &self,
        reader: &EarlyReader<'_>,
        f: &mut TripleVisitor<'_>,
    ) -> ControlFlow<()> {
        if !self.lazy {
            return each(self.iter_all(), f);
        }
        self.inner.for_each_triple_early(reader, &mut |t| {
            self.hand(1);
            f(t)
        })
    }
}

// ---- the lazy scans of every store ---------------------------------------------

/// The keys to read a store's lists at: each one it has, and one it has not.
struct Keys {
    subs: Vec<EntityLiteralId>,
    preds: Vec<PredId>,
    objs: Vec<EntityLiteralId>,
    sp: Vec<(EntityLiteralId, PredId)>,
    po: Vec<(PredId, EntityLiteralId)>,
}

/// The smallest id not in `set`.
fn absent(set: &BTreeSet<u32>) -> u32 {
    (0..).find(|i| !set.contains(i)).unwrap()
}

fn keys<S: TripleSource + ?Sized>(st: &S) -> Keys {
    let all = st.iter_all();
    let subs: BTreeSet<u32> = all.iter().map(|t| t.sub).collect();
    let preds: BTreeSet<u32> = all.iter().map(|t| t.pred).collect();
    let objs: BTreeSet<u32> = all.iter().map(|t| t.obj).collect();
    let (no_s, no_p, no_o) = (absent(&subs), absent(&preds), absent(&objs));
    let mut sp: BTreeSet<(u32, u32)> = all.iter().map(|t| (t.sub, t.pred)).collect();
    let mut po: BTreeSet<(u32, u32)> = all.iter().map(|t| (t.pred, t.obj)).collect();
    for &s in subs.iter().take(50) {
        sp.insert((s, no_p));
    }
    for &p in &preds {
        po.insert((p, no_o));
        sp.insert((no_s, p));
    }
    Keys {
        subs: subs.into_iter().chain([no_s]).collect(),
        preds: preds.into_iter().chain([no_p]).collect(),
        objs: objs.into_iter().chain([no_o]).collect(),
        sp: sp.into_iter().collect(),
        po: po.into_iter().collect(),
    }
}

/// A store's lists at `Keys`, read by its list methods.
struct Lists {
    po_by_s: Vec<Vec<(u32, u32)>>,
    o_by_sp: Vec<Vec<u32>>,
    ps_by_o: Vec<Vec<(u32, u32)>>,
    s_by_po: Vec<Vec<u32>>,
    so_by_p: Vec<Vec<(u32, u32)>>,
    all: Vec<IdTriple>,
}

fn lists<S: TripleSource + ?Sized>(st: &S, k: &Keys) -> Lists {
    Lists {
        po_by_s: k.subs.iter().map(|&s| st.po_by_s(s)).collect(),
        o_by_sp: k.sp.iter().map(|&(s, p)| st.o_by_sp(s, p)).collect(),
        ps_by_o: k.objs.iter().map(|&o| st.ps_by_o(o)).collect(),
        s_by_po: k.po.iter().map(|&(p, o)| st.s_by_po(p, o)).collect(),
        so_by_p: k.preds.iter().map(|&p| st.so_by_p(p)).collect(),
        all: st.iter_all(),
    }
}

/// Run `scan` with a visitor that breaks at its `stop`-th item (`None`:
/// never): the items visited and the flow returned.
fn visit<T>(
    stop: Option<usize>,
    scan: impl FnOnce(&mut dyn FnMut(T) -> ControlFlow<()>) -> ControlFlow<()>,
) -> (Vec<T>, ControlFlow<()>) {
    let mut got = Vec::new();
    let flow = scan(&mut |x| {
        got.push(x);
        if Some(got.len()) == stop {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    });
    (got, flow)
}

/// The scan of `want` visits it whole (and continues), and stops exactly
/// at every break point tried (and breaks): around the RocksDB seek budget
/// and the 1024-triple polls, half way, at the end and at `extra`.
fn check_scan<T: PartialEq + Debug>(
    want: &[T],
    extra: &[usize],
    ctx: &dyn Fn() -> String,
    scan: impl Fn(&mut dyn FnMut(T) -> ControlFlow<()>) -> ControlFlow<()>,
) {
    let (got, flow) = visit(None, &scan);
    assert!(got == want, "{}: visited {got:?}, listed {want:?}", ctx());
    assert_eq!(flow, ControlFlow::Continue(()), "{}: whole", ctx());
    let n = want.len();
    let mut stops: Vec<usize> = [1, 2, 63, 64, 65, 1023, 1024, 1025, 2047, 2048, 2049]
        .into_iter()
        .chain([n / 2, n.saturating_sub(1), n])
        .chain(extra.iter().copied())
        .collect();
    if n > 2048 {
        // Where the seeks of a RocksDB walk may end (one subject per 256
        // triples, at most 64 subjects in).
        stops.extend(60..=90);
    }
    stops.retain(|&k| (1..=n).contains(&k));
    stops.sort_unstable();
    stops.dedup();
    for k in stops {
        let (got, flow) = visit(Some(k), &scan);
        assert!(got == want[..k], "{}: stopped at {k}", ctx());
        assert_eq!(flow, ControlFlow::Break(()), "{}: stopped at {k}", ctx());
    }
}

/// A reader that may stop after its first triple, and is not cancelled.
const EARLY: EarlyReader<'static> = EarlyReader {
    after: 1,
    cancelled: &|| false,
};

/// Every lazy scan of `st` visits the list `want` holds for it.
fn check_lazy<S: TripleSource + ?Sized>(st: &S, k: &Keys, want: &Lists, ctx: &str) {
    let scope = ReadScope::enter();
    for (&s, want) in k.subs.iter().zip(&want.po_by_s) {
        check_scan(
            want,
            &[],
            &|| format!("{ctx}: for_each_po_by_s({s})"),
            |f| st.for_each_po_by_s(s, &mut |p, o| f((p, o))),
        );
    }
    for (&(s, p), want) in k.sp.iter().zip(&want.o_by_sp) {
        check_scan(
            want,
            &[],
            &|| format!("{ctx}: for_each_o_by_sp({s}, {p})"),
            |f| st.for_each_o_by_sp(s, p, &mut |o| f(o)),
        );
    }
    for (&o, want) in k.objs.iter().zip(&want.ps_by_o) {
        check_scan(
            want,
            &[],
            &|| format!("{ctx}: for_each_ps_by_o({o})"),
            |f| st.for_each_ps_by_o(o, &mut |p, s| f((p, s))),
        );
    }
    for (&(p, o), want) in k.po.iter().zip(&want.s_by_po) {
        check_scan(
            want,
            &[],
            &|| format!("{ctx}: for_each_s_by_po({p}, {o})"),
            |f| st.for_each_s_by_po(p, o, &mut |s| f(s)),
        );
    }
    for (&p, want) in k.preds.iter().zip(&want.so_by_p) {
        // Before, at and after the start of each of the first 100 subjects'
        // runs: a RocksDB walk is cut between two runs.
        let runs: Vec<usize> = (0..want.len())
            .filter(|&i| i == 0 || want[i - 1].0 != want[i].0)
            .take(100)
            .flat_map(|i| [i, i + 1])
            .collect();
        check_scan(
            want,
            &runs,
            &|| format!("{ctx}: for_each_so_by_p({p})"),
            |f| st.for_each_so_by_p(p, &mut |s, o| f((s, o))),
        );
        check_scan(
            want,
            &runs,
            &|| format!("{ctx}: for_each_so_by_p_early({p})"),
            |f| st.for_each_so_by_p_early(p, &EARLY, &mut |s, o| f((s, o))),
        );
        // All subjects of the store, some without the predicate, and a few.
        for step in [1, 7] {
            let subs: BTreeSet<u32> = k.subs.iter().copied().step_by(step).collect();
            let subs: Vec<u32> = subs.into_iter().collect();
            let want: Vec<(u32, u32)> = want
                .iter()
                .copied()
                .filter(|(s, _)| subs.binary_search(s).is_ok())
                .collect();
            check_scan(
                &want,
                &[],
                &|| format!("{ctx}: for_each_pair_of(every {step}th, {p})"),
                |f| st.for_each_pair_of(&subs, p, &mut |s, o| f((s, o))),
            );
        }
    }
    // Every predicate's first triples, and every stop among the first 300
    // (a RocksDB full scan seeks its first subjects — one per 256 triples,
    // at most 64 — then reads the rest as `iter_all`).
    let run = |t: &IdTriple| (t.pred, t.sub);
    let stops: Vec<usize> = (0..want.all.len())
        .filter(|&i| i == 0 || want.all[i - 1].pred != want.all[i].pred)
        .flat_map(|i| [i, i + 1, i + 2])
        .chain(1..=300)
        // Around the start of each of the first 100 `(p, s)` runs: a
        // RocksDB full scan is cut between two runs.
        .chain(
            (0..want.all.len())
                .filter(|&i| i == 0 || run(&want.all[i - 1]) != run(&want.all[i]))
                .take(100)
                .flat_map(|i| [i, i + 1]),
        )
        .collect();
    check_scan(
        &want.all,
        &stops,
        &|| format!("{ctx}: for_each_triple"),
        |f| st.for_each_triple(&mut |t| f(t)),
    );
    check_scan(
        &want.all,
        &stops,
        &|| format!("{ctx}: for_each_triple_early"),
        |f| st.for_each_triple_early(&EARLY, &mut |t| f(t)),
    );
    assert_eq!(scope.take_error(), None, "{ctx}: a read error was noted");
}

/// `check_lazy` against `st`'s own lists.
fn check_store<S: TripleSource + ?Sized>(st: &S, ctx: &str) {
    let k = keys(st);
    let want = lists(st, &k);
    assert!(!want.all.is_empty(), "{ctx}: the store is empty");
    check_lazy(st, &k, &want, ctx);
}

/// Random changes to `base` in `overlay`: half the removals hit the dense
/// predicate's first subjects (a whole seek walk's worth), the rest random
/// triples of `base`; the inserts combine its subjects, predicates and
/// objects (some new).
fn churn<B: TripleSource + ?Sized>(overlay: &mut Overlay, base: &B, seed: u64) {
    let mut rng = Rng(seed);
    let all = base.iter_all();
    let k = keys(base);
    let dense = all
        .iter()
        .map(|t| t.pred)
        .max_by_key(|&p| base.pred_distinct_subj(p))
        .unwrap();
    for t in all.iter().filter(|t| t.pred == dense).take(80) {
        if rng.below(2) == 0 {
            overlay.remove(base, *t);
        }
    }
    for _ in 0..400 {
        if rng.below(2) == 0 {
            let t = all[rng.below(all.len() as u32) as usize];
            overlay.remove(base, t);
        } else {
            let pick = |rng: &mut Rng, v: &[u32]| v[rng.below(v.len() as u32) as usize];
            let t = IdTriple::new(
                pick(&mut rng, &k.subs),
                pick(&mut rng, &k.preds),
                pick(&mut rng, &k.objs),
            );
            overlay.insert(base, t);
        }
    }
}

/// The shapes the data is meant to have on every store: short object runs
/// of at most 2048 triples, a dense predicate of more than 2048 triples
/// with short runs, and one with long runs (at least 32 objects a subject).
fn check_shapes<S: TripleSource + ?Sized>(st: &S) {
    let k = keys(st);
    let mut seen = (false, false, false);
    for &p in &k.preds[..k.preds.len() - 1] {
        let (card, subjects) = (st.pred_card(p), st.pred_distinct_subj(p));
        if card >= 32 * subjects {
            seen.2 = true;
        } else if card > 2048 {
            seen.1 = true;
        } else {
            seen.0 = true;
        }
    }
    assert_eq!(
        seen,
        (true, true, true),
        "the data has each predicate shape"
    );
}

#[test]
fn lazy_scans_visit_the_lists_in_order_on_every_store() {
    let tmp = TempDir::new("stores");
    let nt = data_file(tmp.path(), 0x5CA9);

    // In memory: the store, the backend, an overlay over the store.
    let db = Database::build_from_files("ss", &[&nt]).unwrap();
    check_shapes(db.store());
    check_store(db.store(), "TripleStore");
    assert!(matches!(db.backend(), Backend::Memory(_)));
    check_store(db.backend(), "Backend::Memory");
    let mut overlay = Overlay::new();
    churn(&mut overlay, db.store(), 1);
    check_store(&overlay.view(db.store()), "OverlayView<TripleStore>");
    // An overlay that removes everything.
    let mut gone = Overlay::new();
    for t in db.store().iter_all().take(3000) {
        gone.remove(db.store(), t);
    }
    check_store(
        &gone.view(db.store()),
        "OverlayView<TripleStore> (most removed)",
    );
    drop(db);

    // On disk: the lists first, read by the list methods; then the lazy
    // scans of a fresh `DiskTriples` (cold) and again (its long lists
    // cached by then: warm).
    let dir = tmp.path().join("disk");
    let (k, want) = {
        let db = open_disk(&dir, &nt, DiskQueryMode::Stream);
        assert!(matches!(db.backend(), Backend::Disk(_)));
        let k = keys(db.backend());
        let want = lists(db.backend(), &k);
        (k, want)
    };
    {
        let mut db = open_disk(&dir, &nt, DiskQueryMode::Stream);
        check_lazy(db.backend(), &k, &want, "DiskTriples (cold)");
        check_lazy(db.backend(), &k, &want, "DiskTriples (warm)");
        // In a transaction: the overlay's merges over the store.
        db.begin().unwrap();
        for u in [
            "DELETE { ?s ?p ?o } WHERE { ?s ?p ?o FILTER(STRSTARTS(STR(?s), \"http://ex/d1\")) }",
            "DELETE { ?s <http://ex/p2> ?o } WHERE { ?s <http://ex/p2> ?o FILTER(isLiteral(?o)) }",
            "DELETE WHERE { <http://ex/L1> <http://ex/long> ?o }",
            "INSERT DATA { <http://ex/d5> <http://ex/dense> <http://ex/zz> . \
             <http://ex/new> <http://ex/p0> <http://ex/s1> . <http://ex/s3> <http://ex/long> \"w5\" . \
             <http://ex/s3> <http://ex/hub> <http://ex/hub> }",
        ] {
            db.query(u).unwrap();
        }
        check_store(db.backend(), "DiskTriples (in a transaction)");
        db.rollback().unwrap();
        check_lazy(db.backend(), &k, &want, "DiskTriples (rolled back)");
    }
    // The store itself, the database closed: `DiskStore` (its lazy scans
    // are the defaults), `DiskSource` and an overlay over it.
    {
        let store = DiskStore::open(dir.join("kvstore.kv"), 64).unwrap();
        check_lazy(&store, &k, &want, "DiskStore");
        let source = DiskSource::new(&store);
        check_lazy(&source, &k, &want, "DiskSource");
        let mut overlay = Overlay::new();
        churn(&mut overlay, &source, 2);
        check_store(&overlay.view(&source), "OverlayView<DiskSource>");
    }

    #[cfg(feature = "rocksdb")]
    {
        let dir = tmp.path().join("rocks");
        drop(Database::build_rocksdb_from_files("ss", &dir, &[&nt]).unwrap());
        let db = Database::open_rocksdb(&dir).unwrap();
        let Backend::Rocks(rocks) = db.backend() else {
            panic!("not a RocksDB backend");
        };
        check_shapes(rocks);
        check_store(rocks, "RocksStore");
        check_store(db.backend(), "Backend::Rocks");
        let mut overlay = Overlay::new();
        churn(&mut overlay, rocks, 3);
        check_store(&overlay.view(rocks), "OverlayView<RocksStore>");
    }
}

/// Many small predicates around larger ones (N-Triples): 600 predicates of
/// one to five triples each, and among them predicates of 2047, 2048 and
/// 5000 triples — the on-disk full scan reads small predicates together in
/// passes of up to 2048 triples and a larger predicate alone.
fn many_predicates() -> String {
    let mut out = String::new();
    let mut add = |p: &str, n: u32, salt: u32| {
        for j in 0..n {
            out.push_str(&format!(
                "{} {} {} .\n",
                iri(&format!("s{}", (salt * 7 + j) % 300)),
                iri(p),
                iri(&format!("o{}", salt + j * 13))
            ));
        }
    };
    for i in 0..600 {
        add(&format!("m{i}"), i % 5 + 1, i);
        match i {
            200 => add("big", 5000, i),
            350 => add("under", 2047, i),
            351 => add("at", 2048, i),
            _ => {}
        }
    }
    out
}

/// The on-disk full scan over many small predicates visits `iter_all` and
/// stops exactly where the visitor breaks — around the start of every
/// predicate, where a pass may end — through `DiskSource`, `DiskTriples`
/// (cold, with its long lists cached, and in a transaction) and an overlay;
/// and its visitor may read through the list cache.
#[test]
fn full_scans_read_small_predicates_together_in_order() {
    let tmp = TempDir::new("passes");
    let nt = tmp.path().join("many.nt");
    fs::write(&nt, many_predicates()).unwrap();
    let dir = tmp.path().join("disk");
    let check = |st: &dyn TripleSource, ctx: &str| {
        let scope = ReadScope::enter();
        let want = st.iter_all();
        assert!(want.len() > 9000, "{ctx}: {} triples", want.len());
        let stops: Vec<usize> = (0..want.len())
            .filter(|&i| i == 0 || want[i - 1].pred != want[i].pred)
            .flat_map(|i| [i, i + 1])
            .collect();
        check_scan(&want, &stops, &|| format!("{ctx}: for_each_triple"), |f| {
            st.for_each_triple(&mut |t| f(t))
        });
        assert_eq!(scope.take_error(), None, "{ctx}: a read error was noted");
    };
    {
        let mut db = open_disk(&dir, &nt, DiskQueryMode::Stream);
        assert!(matches!(db.backend(), Backend::Disk(_)));
        check(db.backend(), "DiskTriples (cold)");
        // The long lists cached: a pass starts at each of them.
        let preds: BTreeSet<PredId> = db.backend().iter_all().iter().map(|t| t.pred).collect();
        for p in preds {
            let _ = db.backend().so_by_p(p);
        }
        check(db.backend(), "DiskTriples (warm)");
        // A visitor may read through the list cache (as the next pattern of
        // a streamed join does): the scan holds none of its guards while the
        // visitor runs — a cached predicate's pairs included.
        let want = db.backend().iter_all();
        let mut seen = Vec::new();
        let flow = db.backend().for_each_triple(&mut |t| {
            assert!(db.backend().s_by_po(t.pred, t.obj).contains(&t.sub));
            seen.push(t);
            ControlFlow::Continue(())
        });
        assert_eq!(flow, ControlFlow::Continue(()));
        assert!(seen == want, "DiskTriples (warm): nested reads");
        db.begin().unwrap();
        for u in [
            "DELETE WHERE { ?s <http://ex/m3> ?o }",
            "DELETE WHERE { <http://ex/s7> <http://ex/big> ?o }",
            "INSERT DATA { <http://ex/s1> <http://ex/m4> <http://ex/new> . \
             <http://ex/new> <http://ex/at> <http://ex/o1> . <http://ex/new> <http://ex/fresh> <http://ex/o2> }",
        ] {
            db.query(u).unwrap();
        }
        check(db.backend(), "DiskTriples (in a transaction)");
        db.rollback().unwrap();
        check(db.backend(), "DiskTriples (rolled back)");
    }
    let store = DiskStore::open(dir.join("kvstore.kv"), 64).unwrap();
    let source = DiskSource::new(&store);
    assert_eq!(
        source.iter_all(),
        store.try_iter_all().unwrap(),
        "DiskSource lists every triple"
    );
    check(&source, "DiskSource");
    let mut overlay = Overlay::new();
    churn(&mut overlay, &source, 4);
    check(&overlay.view(&source), "OverlayView<DiskSource>");
}

// ---- queries through the lazy scans and through the lists -----------------------

/// One executor setting.
#[derive(Clone, Copy)]
struct Setting {
    name: &'static str,
    options: TopKOptions,
    /// Stream every SELECT, not only those with a `LIMIT`.
    forced: bool,
}

const STREAM: TopKOptions = TopKOptions {
    early_termination: true,
    bounded_heap: false,
    dpb: DpbMode::Off,
};

const SETTINGS: [Setting; 3] = [
    Setting {
        name: "full",
        options: TopKOptions::NONE,
        forced: false,
    },
    Setting {
        name: "stream",
        options: STREAM,
        forced: true,
    },
    Setting {
        name: "auto",
        options: TopKOptions::ALL,
        forced: false,
    },
];

/// Turns the streaming hook off again — also when a query panics.
struct Unforce;

impl Drop for Unforce {
    fn drop(&mut self) {
        force_streaming_on_this_thread(false);
    }
}

type Rows = Vec<Vec<Option<String>>>;

/// `q` evaluated over `st` (with `db`'s dictionary) under `setting`.
fn answer<S: TripleSource>(db: &Database, st: &S, q: &str, setting: Setting) -> Rows {
    let parsed = gstore::parser::sparql::parse(q).unwrap();
    let _unforce = Unforce;
    force_streaming_on_this_thread(setting.forced);
    let ev = Evaluator::new(db.dict(), st).with_topk_options(setting.options);
    match ev.evaluate(&parsed) {
        Ok(QueryResult::Select(rs)) => rs.rows,
        Ok(QueryResult::Ask(b)) => vec![vec![Some(b.to_string())]],
        other => panic!("{q}: unexpected {other:?}"),
    }
}

/// Queries over the dense and long predicates, every triple, and
/// all-variable `EXISTS`.
const FIXED: &[&str] = &[
    "ASK { ?s ?p ?o }",
    "ASK { { ?s ?p ?o } }",
    "ASK { ?s ?p ?s }",
    "ASK { ?s ?p ?o FILTER(?s = ?o) }",
    "SELECT * WHERE { ?s ?p ?o }",
    "SELECT * WHERE { ?s ?p ?o } LIMIT 1",
    "SELECT * WHERE { ?s ?p ?o } LIMIT 3000",
    "SELECT * WHERE { ?s ?p ?o } OFFSET 2390 LIMIT 20",
    "SELECT ?s ?o WHERE { ?s <http://ex/dense> ?o }",
    "SELECT ?s ?o WHERE { ?s <http://ex/dense> ?o } LIMIT 70",
    "ASK { ?s <http://ex/dense> ?o }",
    "ASK { ?s <http://ex/dense> ?o FILTER(isLiteral(?o)) }",
    "ASK { ?s <http://ex/long> \"w700\" . ?s <http://ex/long> ?o }",
    "SELECT ?x ?y WHERE { ?x <http://ex/p1> ?y FILTER EXISTS { ?s <http://ex/dense> ?o FILTER(?o = ?y) } }",
    "SELECT ?x ?y WHERE { ?x <http://ex/p1> ?y FILTER NOT EXISTS { ?s <http://ex/dense> ?o FILTER(?o = ?y) } } LIMIT 9",
    "SELECT ?s ?o WHERE { ?s <http://ex/dense> ?o } OFFSET 60 LIMIT 30",
    "SELECT ?s ?o WHERE { ?s <http://ex/dense> ?o } OFFSET 2100 LIMIT 30",
    "SELECT ?s ?o WHERE { ?s <http://ex/long> ?o } LIMIT 900",
    "SELECT ?s WHERE { ?s <http://ex/dense> <http://ex/hub> } LIMIT 5",
    "SELECT ?s ?p WHERE { ?s ?p <http://ex/hub> } LIMIT 2200",
    "SELECT ?p ?o WHERE { <http://ex/d7> ?p ?o }",
    "SELECT ?p WHERE { <http://ex/d7> ?p <http://ex/hub> }",
    "SELECT ?s ?o WHERE { ?s <http://ex/p1> ?o FILTER EXISTS { ?a ?b ?c } }",
    "SELECT ?s ?o WHERE { ?s <http://ex/p1> ?o FILTER NOT EXISTS { ?a ?b ?c } }",
    "SELECT ?s ?o WHERE { ?s <http://ex/p1> ?o FILTER EXISTS { ?o ?b ?c } }",
    "SELECT ?s ?o WHERE { ?s <http://ex/p1> ?o FILTER NOT EXISTS { ?o ?b ?c } } LIMIT 7",
    "SELECT ?s ?o WHERE { ?s <http://ex/long> ?o FILTER EXISTS { ?s <http://ex/long> \"w3\" } } LIMIT 10",
    "ASK { ?s <http://ex/dense> ?o . ?o <http://ex/p0> ?x }",
    "SELECT ?s ?x WHERE { ?s <http://ex/dense> ?o . ?o ?q ?x } LIMIT 40",
    "SELECT ?s ?x WHERE { ?s <http://ex/dense> ?o . ?o <http://ex/p3> ?x }",
    // All-variable EXISTS against outer values the substitution may or may
    // not turn into constants: unbound (VALUES UNDEF, an OPTIONAL that did
    // not match, a UNION branch that does not bind it), a literal, a term
    // the store does not hold, a computed (synthetic) one, a predicate.
    "SELECT ?x WHERE { VALUES ?x { <http://ex/s1> \"v1\" UNDEF 42 <http://ex/none> <http://ex/p0> } FILTER EXISTS { ?x ?b ?c } }",
    "SELECT ?x WHERE { VALUES ?x { <http://ex/s1> \"v1\" UNDEF 42 <http://ex/none> <http://ex/p0> } FILTER NOT EXISTS { ?a ?x ?c } }",
    "SELECT ?x WHERE { VALUES ?x { <http://ex/hub> \"v1\" UNDEF <http://ex/none> } FILTER EXISTS { ?a ?b ?x } }",
    "SELECT ?s ?y WHERE { ?s <http://ex/p1> ?o OPTIONAL { ?o <http://ex/p2> ?y } FILTER NOT EXISTS { ?y ?b ?c } }",
    "SELECT ?s ?y ?z WHERE { ?s <http://ex/p1> ?o OPTIONAL { ?o <http://ex/p2> ?y OPTIONAL { ?y <http://ex/p3> ?z } } FILTER EXISTS { ?a ?b ?z } } LIMIT 9",
    "SELECT ?s ?c WHERE { { ?s <http://ex/p1> ?o } UNION { ?s <http://ex/p2> ?c } FILTER NOT EXISTS { ?c ?b ?d } }",
    "SELECT ?s ?c WHERE { ?s <http://ex/p1> ?o BIND(CONCAT(\"x\", STR(?o)) AS ?c) FILTER EXISTS { ?c ?b ?d } }",
    "SELECT ?s ?c WHERE { ?s <http://ex/p1> ?o BIND(?o AS ?c) FILTER EXISTS { ?a ?b ?c } } LIMIT 11",
    "ASK { ?s ?p ?o } VALUES ?s { <http://ex/none> }",
    "ASK { ?s ?p ?o FILTER(isLiteral(?s)) }",
    "ASK { ?s ?p ?o MINUS { ?s ?p ?o } }",
    "SELECT * WHERE { { ?s <http://ex/p0> ?o } UNION { ?s ?p ?o } } OFFSET 2380 LIMIT 40",
    "SELECT * WHERE { ?s ?p ?o MINUS { ?s <http://ex/dense> ?x } } LIMIT 30",
    "SELECT * WHERE { ?s <http://ex/p0> ?o OPTIONAL { ?o ?p ?x OPTIONAL { ?x ?q ?y } } } LIMIT 40",
    "SELECT DISTINCT ?p WHERE { ?s ?p ?o } LIMIT 3",
    "SELECT ?s ?o WHERE { ?s ?p ?o } ORDER BY ?p LIMIT 10",
    "SELECT * WHERE { { SELECT ?s WHERE { ?s ?p ?o } OFFSET 2000 LIMIT 5 } ?s ?q ?x }",
];

/// A term of a random query: a variable of `vars`, or a constant.
fn term(rng: &mut Rng, vars: &[&str], constant: impl FnOnce(&mut Rng) -> String) -> String {
    if rng.below(3) == 0 {
        constant(rng)
    } else {
        vars[rng.below(vars.len() as u32) as usize].to_string()
    }
}

fn subject_const(rng: &mut Rng) -> String {
    iri(&format!("s{}", rng.below(80)))
}

fn object_const(rng: &mut Rng) -> String {
    match rng.below(4) {
        0 => format!("\"v{}\"", rng.below(20)),
        1 => iri("hub"),
        _ => iri(&format!("s{}", rng.below(80))),
    }
}

/// A random connected BGP over the random part of the data: one to three
/// patterns (each after the first starts at a variable of the one before),
/// at most one variable predicate, sometimes a `LIMIT` / `OFFSET`.
fn random_query(rng: &mut Rng) -> String {
    let n = 1 + rng.below(3);
    let mut pats = Vec::new();
    let mut var_pred = false;
    let mut prev_obj = "?a".to_string();
    for i in 0..n {
        let s = if i == 0 {
            term(rng, &["?a"], subject_const)
        } else if prev_obj.starts_with('?') {
            prev_obj.clone()
        } else {
            "?a".to_string()
        };
        let p = if !var_pred && rng.below(4) == 0 {
            var_pred = true;
            format!("?p{i}")
        } else {
            iri(&format!("p{}", rng.below(6)))
        };
        let next = format!("?v{i}");
        let o = term(rng, &[next.as_str(), "?a"], object_const);
        prev_obj = o.clone();
        pats.push(format!("{s} {p} {o}"));
    }
    let mut q = format!("SELECT * WHERE {{ {} }}", pats.join(" . "));
    match rng.below(4) {
        0 => q.push_str(&format!(" LIMIT {}", 1 + rng.below(30))),
        1 => q.push_str(&format!(
            " OFFSET {} LIMIT {}",
            rng.below(10),
            1 + rng.below(10)
        )),
        _ => {}
    }
    q
}

fn queries(seed: u64) -> Vec<String> {
    let mut rng = Rng(seed);
    FIXED
        .iter()
        .map(|q| q.to_string())
        .chain((0..60).map(|_| random_query(&mut rng)))
        .collect()
}

/// Every query answers the same rows in the same order through `st`'s lazy
/// scans as through its lists, under every setting; and every setting
/// answers as `full` does.
fn check_queries<S: TripleSource + ?Sized>(db: &Database, st: &S, ctx: &str) {
    let scope = ReadScope::enter();
    let queries = queries(0x0DE5);
    let mut answered = 0;
    for q in &queries {
        let mut full: Option<Rows> = None;
        for setting in SETTINGS {
            let lazy = answer(db, &Probe::new(st, true), q, setting);
            let listed = answer(db, &Probe::new(st, false), q, setting);
            assert!(
                lazy == listed,
                "{ctx} [{}] {q}: lazy {lazy:?}\nlisted {listed:?}",
                setting.name
            );
            match &full {
                None => full = Some(lazy),
                Some(full) => assert!(
                    &lazy == full,
                    "{ctx} [{}] {q}: {lazy:?}\nfull: {full:?}",
                    setting.name
                ),
            }
        }
        let no = [vec![Some("false".to_string())]];
        if full.is_some_and(|rows| !rows.is_empty() && rows != no) {
            answered += 1;
        }
    }
    assert_eq!(scope.take_error(), None, "{ctx}: a read error was noted");
    // The battery means something: most queries have solutions.
    assert!(
        answered * 2 > queries.len(),
        "{ctx}: {answered} of {} answered",
        queries.len()
    );
}

#[test]
fn queries_answer_alike_through_the_lazy_scans_and_through_the_lists() {
    let tmp = TempDir::new("queries");
    let nt = data_file(tmp.path(), 0x5CA9);
    let db = Database::build_from_files("ss", &[&nt]).unwrap();
    check_queries(&db, db.store(), "memory");
    drop(db);
    let db = open_disk(&tmp.path().join("disk"), &nt, DiskQueryMode::Stream);
    check_queries(&db, db.backend(), "disk/stream");
    drop(db);
    #[cfg(feature = "rocksdb")]
    {
        let dir = tmp.path().join("rocks");
        drop(Database::build_rocksdb_from_files("ss", &dir, &[&nt]).unwrap());
        let db = Database::open_rocksdb(&dir).unwrap();
        check_queries(&db, db.backend(), "rocksdb");
    }
}

/// The changes the transaction tests make: whole subjects of the dense
/// predicate, a long run and literals go; new triples (some new terms) come.
const TXN_UPDATES: &[&str] = &[
    "DELETE { ?s ?p ?o } WHERE { ?s ?p ?o FILTER(STRSTARTS(STR(?s), \"http://ex/d1\")) }",
    "DELETE { ?s <http://ex/p2> ?o } WHERE { ?s <http://ex/p2> ?o FILTER(isLiteral(?o)) }",
    "DELETE WHERE { <http://ex/L1> <http://ex/long> ?o }",
    "INSERT DATA { <http://ex/d5> <http://ex/dense> <http://ex/zz> . \
     <http://ex/new> <http://ex/p0> <http://ex/s1> . <http://ex/s3> <http://ex/long> \"w5\" . \
     <http://ex/s3> <http://ex/p1> <http://ex/hub> . <http://ex/zz> <http://ex/p3> \"v1\" }",
];

#[test]
fn queries_answer_alike_inside_a_stream_transaction() {
    // A Stream-mode store reads through its transaction overlay: the lazy
    // merges of the overlay over the on-disk scans.
    let tmp = TempDir::new("txn_queries");
    let nt = data_file(tmp.path(), 0x5CA9);
    let mut db = open_disk(&tmp.path().join("disk"), &nt, DiskQueryMode::Stream);
    db.begin().unwrap();
    for u in TXN_UPDATES {
        db.query(u).unwrap();
    }
    check_queries(&db, db.backend(), "disk/stream in a transaction");
    db.rollback().unwrap();
}

/// `ASK { ?s ?p ?o }` and its `EXISTS` / `NOT EXISTS` forms on `db`, one
/// answer (debug-printed) per query.
fn all_variable_answers(db: &mut Database) -> Vec<String> {
    [
        "ASK { ?s ?p ?o }",
        "SELECT ?x WHERE { VALUES ?x { 1 } FILTER EXISTS { ?s ?p ?o } }",
        "SELECT ?x WHERE { VALUES ?x { 1 } FILTER NOT EXISTS { ?s ?p ?o } }",
        "ASK { ?s ?p ?o FILTER(true) }",
    ]
    .iter()
    .map(|q| format!("{:?}", select(db, q)))
    .collect()
}

#[test]
fn the_triple_count_answer_follows_a_transaction_on_every_layout() {
    // One default-graph triple. In a transaction it is inserted again (no
    // change), then deleted (empty), then another is inserted and deleted
    // again: the count path (early termination on) must answer at each step
    // as the scan does (early termination off), and as the expected
    // emptiness says.
    let tmp = TempDir::new("txn_count");
    let data = tmp.path().join("one.nt");
    fs::write(&data, "<http://ex/a> <http://ex/p> <http://ex/b> .\n").unwrap();
    let steps: &[(&str, bool)] = &[
        (
            "INSERT DATA { <http://ex/a> <http://ex/p> <http://ex/b> }",
            true,
        ),
        (
            "DELETE DATA { <http://ex/a> <http://ex/p> <http://ex/b> }",
            false,
        ),
        (
            "DELETE DATA { <http://ex/a> <http://ex/p> <http://ex/b> }",
            false,
        ),
        ("INSERT DATA { <http://ex/c> <http://ex/q> \"x\" }", true),
        ("DELETE DATA { <http://ex/c> <http://ex/q> \"x\" }", false),
        (
            "INSERT DATA { GRAPH <http://ex/g> { <http://ex/a> <http://ex/p> <http://ex/b> } }",
            false,
        ),
    ];
    for layout in layouts() {
        let scratch = TempDir::new("txn_count_db");
        let mut db = open_layout(layout, &data, scratch.path());
        db.begin().unwrap();
        for (i, (u, holds)) in steps.iter().enumerate() {
            db.query(u)
                .unwrap_or_else(|e| panic!("{layout:?}: {u}: {e}"));
            db.set_topk_options(TopKOptions::ALL);
            let counted = all_variable_answers(&mut db);
            db.set_topk_options(TopKOptions::NONE);
            let scanned = all_variable_answers(&mut db);
            assert_eq!(counted, scanned, "{layout:?} step {}: {u}", i + 1);
            let want = format!("{:?}", vec![vec![Some(holds.to_string())]]);
            assert_eq!(counted[0], want, "{layout:?} step {}: {u}", i + 1);
        }
        db.rollback().unwrap();
        db.set_topk_options(TopKOptions::ALL);
        assert_eq!(
            select(&mut db, "ASK { ?s ?p ?o }"),
            vec![vec![Some("true".to_string())]],
            "{layout:?}: rolled back"
        );
    }
}

// ---- cancellation and early stops (work counters) ---------------------------------

/// 40000 triples, 10000 on each of four predicates.
fn forty_thousand() -> Database {
    let nt: String = (0..40_000)
        .map(|i| {
            format!(
                "<http://ex/s{i}> <http://ex/p{}> <http://ex/o{i}> .\n",
                i % 4
            )
        })
        .collect();
    Database::build_from_str("forty", &nt).unwrap()
}

#[test]
fn a_cancelled_scan_of_every_triple_stops_at_the_next_poll() {
    let db = forty_thousand();
    // `(query, setting, FILTER pushdown, triples read)`: the flag rises at
    // the 1500th triple; a scan stops at its next poll, after the 2048th —
    // not at the end of the 40000. A FILTER pushed into the BGP (the
    // default) is checked inside the scan, which polls after every 1024th
    // triple (and every 1024th row the FILTER drops): it stops there too.
    // Run after the pattern (pushdown off), the streaming executor's FILTER
    // polls at every solution it rejects: that one stops at the 1500th.
    let cases = [
        (
            "SELECT * WHERE { ?s ?p ?o }",
            SETTINGS[0],
            FilterPushdown::On,
            2048,
        ),
        (
            "SELECT * WHERE { ?s ?p ?o }",
            SETTINGS[1],
            FilterPushdown::On,
            2048,
        ),
        (
            "SELECT * WHERE { ?s ?p ?o } LIMIT 39000",
            SETTINGS[2],
            FilterPushdown::On,
            2048,
        ),
        (
            "ASK { ?s ?p ?o FILTER(?s = ?o) }",
            SETTINGS[0],
            FilterPushdown::On,
            2048,
        ),
        (
            "ASK { ?s ?p ?o FILTER(?s = ?o) }",
            SETTINGS[2],
            FilterPushdown::On,
            2048,
        ),
        (
            "ASK { ?s ?p ?o FILTER(?s = ?o) }",
            SETTINGS[0],
            FilterPushdown::Off,
            2048,
        ),
        (
            "ASK { ?s ?p ?o FILTER(?s = ?o) }",
            SETTINGS[2],
            FilterPushdown::Off,
            1500,
        ),
    ];
    for (q, setting, pushdown, read) in cases {
        let mut st = Probe::new(db.store(), true);
        st.trip = 1500;
        let parsed = gstore::parser::sparql::parse(q).unwrap();
        let out = {
            let _unforce = Unforce;
            let _pushdown = filter_pushdown_on_this_thread(pushdown);
            force_streaming_on_this_thread(setting.forced);
            Evaluator::new(db.dict(), &st)
                .with_topk_options(setting.options)
                .with_cancel(Arc::clone(&st.flag))
                .evaluate(&parsed)
        };
        assert!(
            matches!(out, Err(GStoreError::Cancelled)),
            "[{}] {q} ({pushdown:?}): {out:?}",
            setting.name
        );
        assert_eq!(
            st.handed.get(),
            read,
            "[{}] {q} ({pushdown:?}): triples read",
            setting.name
        );
    }
}

#[test]
fn early_stops_read_only_the_triples_they_need() {
    let db = forty_thousand();
    let cases: [(&str, u64, &str); 6] = [
        ("SELECT * WHERE { ?s ?p ?o } LIMIT 1", 1, "1 row"),
        (
            "SELECT ?s WHERE { ?s <http://ex/p2> ?o } LIMIT 1",
            1,
            "1 row",
        ),
        ("ASK { ?s ?p ?o }", 0, "true"),
        ("ASK { { ?s ?p ?o } }", 0, "true"),
        ("ASK { ?s ?p ?s }", 40_000, "false"),
        (
            "SELECT ?s WHERE { ?s <http://ex/p2> ?o FILTER EXISTS { ?a ?b ?c } }",
            10_000,
            "10000 rows",
        ),
    ];
    for (q, read, want) in cases {
        let st = Probe::new(db.store(), true);
        let rows = answer(&db, &st, q, SETTINGS[2]);
        let got = match rows.as_slice() {
            [row] if row.len() == 1 && matches!(row[0].as_deref(), Some("true" | "false")) => {
                row[0].clone().unwrap()
            }
            _ => format!(
                "{} row{}",
                rows.len(),
                if rows.len() == 1 { "" } else { "s" }
            ),
        };
        assert_eq!(got, want, "{q}");
        assert_eq!(st.handed.get(), read, "{q}: triples read");
    }
    // An empty store: the count path answers false.
    let empty = TripleStore::new();
    let db = Database::build_from_str("empty", "").unwrap();
    assert_eq!(
        answer(
            &db,
            &Probe::new(&empty, true),
            "ASK { ?s ?p ?o }",
            SETTINGS[2]
        ),
        vec![vec![Some("false".to_string())]]
    );
}

// ---- the count path per dataset, on every layout ------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Layout {
    Memory,
    Snapshot,
    DiskMaterialize,
    DiskStream,
    #[cfg(feature = "rocksdb")]
    RocksDb,
}

fn layouts() -> Vec<Layout> {
    #[allow(unused_mut)]
    let mut v = vec![
        Layout::Memory,
        Layout::Snapshot,
        Layout::DiskMaterialize,
        Layout::DiskStream,
    ];
    #[cfg(feature = "rocksdb")]
    v.push(Layout::RocksDb);
    v
}

fn open_layout(layout: Layout, data: &Path, scratch: &Path) -> Database {
    let mut db = match layout {
        Layout::Memory => Database::build_from_files("ss", &[data]).unwrap(),
        Layout::Snapshot => {
            let dir = scratch.join("snapshot");
            Database::build_from_files("ss", &[data])
                .unwrap()
                .save(&dir)
                .unwrap();
            Database::open(&dir).unwrap()
        }
        Layout::DiskMaterialize => {
            open_disk(&scratch.join("disk"), data, DiskQueryMode::Materialize)
        }
        Layout::DiskStream => open_disk(&scratch.join("disk"), data, DiskQueryMode::Stream),
        #[cfg(feature = "rocksdb")]
        Layout::RocksDb => {
            let dir = scratch.join("rocks");
            drop(Database::build_rocksdb_from_files("ss", &dir, &[data]).unwrap());
            Database::open_rocksdb(&dir).unwrap()
        }
    };
    db.set_query_cache_size(0);
    db
}

fn select(db: &mut Database, q: &str) -> Rows {
    match db.query(q) {
        Ok(QueryResult::Select(rs)) => rs.rows,
        Ok(QueryResult::Ask(b)) => vec![vec![Some(b.to_string())]],
        other => panic!("{q}: unexpected {other:?}"),
    }
}

/// The markers `<r> <m> ?o` of the default graph and of each named graph.
fn markers(db: &mut Database) -> Vec<String> {
    let mut out: Vec<String> = select(db, "SELECT ?o WHERE { <http://ex/r> <http://ex/m> ?o }")
        .into_iter()
        .map(|r| format!("default {}", r[0].clone().unwrap()))
        .collect();
    out.extend(
        select(
            db,
            "SELECT ?g ?o WHERE { GRAPH ?g { <http://ex/r> <http://ex/m> ?o } }",
        )
        .into_iter()
        .map(|r| format!("{} {}", r[0].clone().unwrap(), r[1].clone().unwrap())),
    );
    out.sort();
    out
}

/// The default graph is empty, `g1` holds a triple, `g2` and `g9` do not
/// exist: an `EXISTS { ?s ?p ?o }` answered by the wrong dataset's triple
/// count would insert where it should not, and not where it should.
const DATASET: &str = "@prefix : <http://ex/> .\nGRAPH :g1 { :a :p :b . }\n";

/// `(update, inserts its marker)`.
const UPDATES: &[(&str, bool)] = &[
    ("WITH <http://ex/g1> INSERT { <http://ex/r> <http://ex/m> \"1\" } WHERE { FILTER EXISTS { ?s ?p ?o } }", true),
    ("WITH <http://ex/g1> INSERT { <http://ex/r> <http://ex/m> \"2\" } WHERE { FILTER NOT EXISTS { ?s ?p ?o } }", false),
    ("WITH <http://ex/g2> INSERT { <http://ex/r> <http://ex/m> \"3\" } WHERE { FILTER NOT EXISTS { ?s ?p ?o } }", true),
    ("WITH <http://ex/g9> INSERT { <http://ex/r> <http://ex/m> \"4\" } WHERE { FILTER EXISTS { ?s ?p ?o } }", false),
    ("INSERT { GRAPH <http://ex/g5> { <http://ex/r> <http://ex/m> \"5\" } } USING <http://ex/g1> WHERE { FILTER EXISTS { ?s ?p ?o } }", true),
    ("INSERT { GRAPH <http://ex/g5> { <http://ex/r> <http://ex/m> \"6\" } } USING <http://ex/g9> WHERE { FILTER EXISTS { ?s ?p ?o } }", false),
    ("INSERT { GRAPH <http://ex/g5> { <http://ex/r> <http://ex/m> \"7\" } } WHERE { FILTER EXISTS { ?s ?p ?o } }", false),
    ("INSERT { <http://ex/r> <http://ex/m> \"8\" } USING <http://ex/g9> WHERE { FILTER NOT EXISTS { ?s ?p ?o } }", true),
    ("INSERT { <http://ex/r> <http://ex/m> \"9\" } WHERE { FILTER NOT EXISTS { ?s ?p ?o } }", false),
];

#[test]
fn an_all_variable_exists_answers_for_the_dataset_matched() {
    let tmp = TempDir::new("dataset");
    let data = tmp.path().join("data.trig");
    fs::write(&data, DATASET).unwrap();
    let want = vec![
        "<http://ex/g1> \"1\"".to_string(),
        "<http://ex/g2> \"3\"".to_string(),
        "<http://ex/g5> \"5\"".to_string(),
        "default \"8\"".to_string(),
    ];
    let t = || vec![vec![Some("true".to_string())]];
    let f = || vec![vec![Some("false".to_string())]];
    for layout in layouts() {
        for options in [TopKOptions::ALL, TopKOptions::NONE] {
            let ctx = format!("{layout:?} early_termination={}", options.early_termination);
            let scratch = TempDir::new("dataset_db");
            let mut db = open_layout(layout, &data, scratch.path());
            db.set_topk_options(options);
            assert_eq!(
                select(&mut db, "ASK { ?s ?p ?o }"),
                f(),
                "{ctx}: empty default graph"
            );
            assert_eq!(
                select(&mut db, "ASK { GRAPH <http://ex/g1> { ?s ?p ?o } }"),
                t(),
                "{ctx}: g1"
            );
            for (i, (u, inserts)) in UPDATES.iter().enumerate() {
                let before = markers(&mut db).len();
                db.query(u).unwrap_or_else(|e| panic!("{ctx}: {u}: {e}"));
                let after = markers(&mut db).len();
                assert_eq!(after > before, *inserts, "{ctx}: update {}: {u}", i + 1);
            }
            assert_eq!(markers(&mut db), want, "{ctx}");
            assert_eq!(select(&mut db, "ASK { ?s ?p ?o }"), t(), "{ctx}: marker 8");

            // A transaction that empties the default graph, then rolls back.
            db.begin().unwrap();
            db.query("DELETE WHERE { ?s ?p ?o }").unwrap();
            assert_eq!(select(&mut db, "ASK { ?s ?p ?o }"), f(), "{ctx}: emptied");
            assert_eq!(
                select(&mut db, "SELECT ?x WHERE { VALUES ?x { <http://ex/x> } FILTER NOT EXISTS { ?s ?p ?o } }"),
                vec![vec![Some("<http://ex/x>".to_string())]],
                "{ctx}: emptied"
            );
            db.rollback().unwrap();
            assert_eq!(
                select(&mut db, "ASK { ?s ?p ?o }"),
                t(),
                "{ctx}: rolled back"
            );
        }
    }
}
