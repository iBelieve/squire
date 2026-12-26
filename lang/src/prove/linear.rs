//! The arithmetic of the prover: sums of whole numbers, what is known of
//! them, and whether something follows from that.
//!
//! A [`Sum`] is `3 * a - b + 7`, over unknowns. What is known is a
//! [`Fact`]: that a sum is not negative, or is zero, or several of those
//! joined by and and or. A Bool is an unknown that is 0 or 1. To prove a
//! fact, [`Unknowns::follows`] takes its opposite along with what is known,
//! and looks for a contradiction: it eliminates one unknown after the other
//! (Fourier and Motzkin's way), rounding to whole numbers as it goes.
//!
//! Most is known as an `or`, and trying each side of each would take twice
//! as long for each `or` more. So it first looks for numbers that suit the
//! sums. An `or` that they suit too has nothing to say yet: only one that
//! they do not suit is tried, one side after the other. Each contradiction
//! notes which sides it comes from ([`Sides`]), and if it does not need the
//! side tried, the others need no try.
//!
//! It gives up past a fixed amount of work. So "yes" is certain, and "no"
//! only means that it found no proof.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::hash::{BuildHasherDefault, Hasher};
use std::rc::Rc;

/// Hashes quickly, and the same each time: what a proof looks at first, and
/// so what it finds before it gives up, must not differ from run to run.
#[derive(Default)]
pub struct Quick(u64);

impl Hasher for Quick {
    fn finish(&self) -> u64 {
        // A table goes by the top bits and the bottom ones.
        self.0 ^ (self.0 >> 29)
    }

    fn write(&mut self, bytes: &[u8]) {
        for part in bytes.chunks(8) {
            let mut word = [0; 8];
            word[..part.len()].copy_from_slice(part);
            self.write_u64(u64::from_le_bytes(word));
        }
    }

    fn write_u32(&mut self, n: u32) {
        self.write_u64(n.into());
    }

    fn write_u64(&mut self, n: u64) {
        self.0 = (self.0.rotate_left(5) ^ n).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    }

    fn write_i128(&mut self, n: i128) {
        self.write_u64(n as u64);
    }

    fn write_usize(&mut self, n: usize) {
        self.write_u64(n as u64);
    }
}

pub type HashMap<K, V> = std::collections::HashMap<K, V, BuildHasherDefault<Quick>>;
pub type HashSet<K> = std::collections::HashSet<K, BuildHasherDefault<Quick>>;

/// An unknown whole number, by its place in [`Unknowns`].
pub type Unknown = u32;

/// `a * x + b * y + ... + constant`: no unknown twice, in order, and none
/// times 0.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default)]
pub struct Sum {
    pub terms: Vec<(Unknown, i128)>,
    pub constant: i128,
}

/// The largest number the prover works with. What would be larger is
/// unknown to it, so that none of its own sums overflows.
const HUGE: i128 = 1 << 100;

/// How many times `terms` have `x`.
fn count(terms: &[(Unknown, i128)], x: Unknown) -> i128 {
    match terms.binary_search_by_key(&x, |t| t.0) {
        Ok(i) => terms[i].1,
        Err(_) => 0,
    }
}

fn small(n: i128) -> Option<i128> {
    (-HUGE..=HUGE).contains(&n).then_some(n)
}

impl Sum {
    pub fn number(n: i128) -> Sum {
        Sum {
            terms: Vec::new(),
            constant: n,
        }
    }

    pub fn unknown(x: Unknown) -> Sum {
        Sum {
            terms: vec![(x, 1)],
            constant: 0,
        }
    }

    /// What `x` is if this is 0 and has `x` once.
    pub fn gives(&self, x: Unknown) -> Option<Sum> {
        let n = self.count(x);
        if n.abs() != 1 {
            return None;
        }
        // n * x + rest = 0, so x = -n * rest.
        let rest = Sum {
            terms: self.terms.iter().filter(|(y, _)| *y != x).copied().collect(),
            constant: self.constant,
        };
        rest.times(-n)
    }

    /// Its value, if it has no unknowns.
    pub fn known(&self) -> Option<i128> {
        self.terms.is_empty().then_some(self.constant)
    }

    /// `self + by * other`, or None if a number in it is too big.
    pub fn plus(&self, by: i128, other: &Sum) -> Option<Sum> {
        let mut terms = Vec::with_capacity(self.terms.len() + other.terms.len());
        let (mut a, mut b) = (self.terms.iter().peekable(), other.terms.iter().peekable());
        loop {
            let (x, n) = match (a.peek(), b.peek()) {
                (Some(&&(x, n)), Some(&&(y, m))) if x == y => {
                    a.next();
                    b.next();
                    (x, small(m.checked_mul(by)?)?.checked_add(n)?)
                }
                (Some(&&(x, n)), Some(&&(y, _))) if x < y => {
                    a.next();
                    (x, n)
                }
                (Some(&&(x, n)), None) => {
                    a.next();
                    (x, n)
                }
                (_, Some(&&(y, m))) => {
                    b.next();
                    (y, m.checked_mul(by)?)
                }
                (None, None) => break,
            };
            if n != 0 {
                terms.push((x, small(n)?));
            }
        }
        let constant = small(other.constant.checked_mul(by)?.checked_add(self.constant)?)?;
        Some(Sum { terms, constant })
    }

    pub fn minus(&self, other: &Sum) -> Option<Sum> {
        self.plus(-1, other)
    }

    pub fn times(&self, by: i128) -> Option<Sum> {
        Sum::default().plus(by, self)
    }

    /// `self + n`.
    pub fn and(&self, n: i128) -> Option<Sum> {
        self.plus(1, &Sum::number(n))
    }

    fn opposite(&self) -> Sum {
        Sum {
            terms: self.terms.iter().map(|(x, n)| (*x, -n)).collect(),
            constant: -self.constant,
        }
    }

    /// The same, if it says that it is 0 or more, as tight as that is for
    /// whole numbers: `2 * x >= 1` is `x >= 1`.
    fn tight(mut self) -> Sum {
        let by = self.terms.iter().fold(0, |d, (_, n)| divisor(d, *n));
        if by > 1 {
            self.terms.iter_mut().for_each(|(_, n)| *n /= by);
            self.constant = self.constant.div_euclid(by);
        }
        self
    }

    /// How many times it has `x`.
    fn count(&self, x: Unknown) -> i128 {
        count(&self.terms, x)
    }

    /// Make this `n * a + m * b`, as tight as [`Sum::tight`]. False if a number
    /// in it is too big.
    fn join(&mut self, [(n, a), (m, b)]: [(i128, &Row); 2]) -> bool {
        self.terms.clear();
        let (mut i, mut j) = (0, 0);
        let mut by = 0;
        let sum = |c: i128, d: i128| small(small(c.checked_mul(n)?)?.checked_add(small(d.checked_mul(m)?)?)?);
        while i < a.terms.len() || j < b.terms.len() {
            let x = a.terms.get(i).map_or(Unknown::MAX, |t| t.0);
            let y = b.terms.get(j).map_or(Unknown::MAX, |t| t.0);
            let (mut c, mut d) = (0, 0);
            if x <= y {
                c = a.terms[i].1;
                i += 1;
            }
            if y <= x {
                d = b.terms[j].1;
                j += 1;
            }
            let Some(count) = sum(c, d) else { return false };
            if count != 0 {
                self.terms.push((x.min(y), count));
                by = if by == 1 { 1 } else { divisor(by, count) };
            }
        }
        let Some(constant) = sum(a.constant, b.constant) else {
            return false;
        };
        self.constant = constant;
        if by > 1 {
            self.terms.iter_mut().for_each(|(_, n)| *n /= by);
            self.constant = constant.div_euclid(by);
        }
        true
    }

    /// With `with(x)` for each unknown `x` that it gives one for.
    pub fn replace(&self, with: &HashMap<Unknown, Sum>) -> Option<Sum> {
        if !self.terms.iter().any(|(x, _)| with.contains_key(x)) {
            return Some(self.clone());
        }
        let mut out = Sum::number(self.constant);
        for (x, n) in &self.terms {
            out = match with.get(x) {
                Some(sum) => out.plus(*n, sum)?,
                None => out.plus(*n, &Sum::unknown(*x))?,
            };
        }
        Some(out)
    }
}

/// Something known, or to prove.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Fact {
    True,
    False,
    /// The sum is 0 or more.
    NotNegative(Sum),
    /// The sum is 0.
    Zero(Sum),
    All(Vec<Rc<Fact>>),
    Any(Vec<Rc<Fact>>),
}

use Fact::{All, Any, False, NotNegative, True, Zero};

impl Fact {
    pub fn is(b: bool) -> Fact {
        if b { True } else { False }
    }

    /// `sum >= 0`; None, as of the others here, if a number in it is too big
    /// to say.
    fn not_negative(sum: Option<Sum>) -> Option<Fact> {
        let sum = sum?;
        Some(match sum.known() {
            Some(n) => Fact::is(n >= 0),
            None => NotNegative(sum),
        })
    }

    /// `a >= b`.
    pub fn at_least(a: &Sum, b: &Sum) -> Option<Fact> {
        Fact::not_negative(a.minus(b))
    }

    /// `a > b`.
    pub fn more(a: &Sum, b: &Sum) -> Option<Fact> {
        Fact::not_negative(a.minus(b).and_then(|d| d.and(-1)))
    }

    /// `a == b`.
    pub fn same(a: &Sum, b: &Sum) -> Option<Fact> {
        let sum = a.minus(b)?;
        Some(match sum.known() {
            Some(n) => Fact::is(n == 0),
            None => Zero(sum),
        })
    }

    /// `a` and `b`.
    pub fn both(a: Fact, b: Fact) -> Fact {
        Fact::all([a, b])
    }

    pub fn either(a: Fact, b: Fact) -> Fact {
        Fact::any([a, b])
    }

    pub fn all(facts: impl IntoIterator<Item = Fact>) -> Fact {
        let mut out = Vec::new();
        for fact in facts {
            match fact {
                True => {}
                False => return False,
                All(more) => out.extend(more),
                fact => out.push(Rc::new(fact)),
            }
        }
        match out.len() {
            0 => True,
            1 => (*out[0]).clone(),
            _ => All(out),
        }
    }

    pub fn any(facts: impl IntoIterator<Item = Fact>) -> Fact {
        let mut out = Vec::new();
        for fact in facts {
            match fact {
                False => {}
                True => return True,
                Any(more) => out.extend(more),
                fact => out.push(Rc::new(fact)),
            }
        }
        match out.len() {
            0 => False,
            1 => (*out[0]).clone(),
            _ => Any(out),
        }
    }

    /// Its opposite.
    pub fn not(&self) -> Fact {
        // The numbers in a sum are at most HUGE, so one more is no trouble.
        let below = |sum: &Sum, by: i128| {
            let terms = sum.terms.iter().map(|(x, n)| (*x, n * by)).collect();
            NotNegative(Sum {
                terms,
                constant: sum.constant * by - 1,
            })
        };
        match self {
            True => False,
            False => True,
            NotNegative(sum) => below(sum, -1),
            Zero(sum) => Any(vec![Rc::new(below(sum, -1)), Rc::new(below(sum, 1))]),
            All(facts) => Fact::any(facts.iter().map(|f| f.not())),
            Any(facts) => Fact::all(facts.iter().map(|f| f.not())),
        }
    }

    /// With `with(x)` for each unknown that it gives one for. None if a
    /// number in it is too big.
    pub fn replace(&self, with: &HashMap<Unknown, Sum>) -> Option<Fact> {
        let each = |facts: &[Rc<Fact>]| facts.iter().map(|f| f.replace(with)).collect::<Option<Vec<_>>>();
        Some(match self {
            True => True,
            False => False,
            NotNegative(sum) => Fact::not_negative(sum.replace(with))?,
            Zero(sum) => Fact::same(&sum.replace(with)?, &Sum::default())?,
            All(facts) => Fact::all(each(facts)?),
            Any(facts) => Fact::any(each(facts)?),
        })
    }

    /// Call `f` with each unknown in it.
    pub fn unknowns(&self, f: &mut impl FnMut(Unknown)) {
        match self {
            True | False => {}
            NotNegative(sum) | Zero(sum) => sum.terms.iter().for_each(|(x, _)| f(*x)),
            All(facts) | Any(facts) => facts.iter().for_each(|fact| fact.unknowns(f)),
        }
    }
}

/// What is known at one place. What it is told that follows at a glance from
/// what it was told before is left out: a proof looks at only so many.
#[derive(Debug, Clone, Default)]
pub struct Facts {
    all: Vec<Rc<Fact>>,
    seen: Rc<Seen>,
    /// What each unknown can be at all.
    bounds: Bounds,
}

/// The least and the most of each unknown, wherever it is met.
type Bounds = Rc<RefCell<Vec<[Option<i128>; 2]>>>;

/// The facts there are, to find them by.
#[derive(Debug, Clone, Default)]
struct Seen {
    sums: Sums,
    choices: HashSet<Rc<Fact>>,
}

impl std::ops::Deref for Facts {
    type Target = [Rc<Fact>];

    fn deref(&self) -> &[Rc<Fact>] {
        &self.all
    }
}

impl Facts {
    /// Add `fact`. False if that cannot be, with the others.
    pub fn add(&mut self, fact: &Fact) -> bool {
        let settled = self.seen.settle(fact, &self.bounds.borrow());
        match settled {
            True => true,
            False => false,
            All(facts) => facts.iter().all(|fact| self.add(fact)),
            fact => {
                let fact = Rc::new(fact);
                Rc::make_mut(&mut self.seen).note(&fact);
                self.all.push(fact);
                true
            }
        }
    }

    /// Take out all but the first `n`.
    pub fn truncate(&mut self, n: usize) {
        if n < self.all.len() {
            self.all.truncate(n);
            let mut seen = Seen::default();
            self.all.iter().for_each(|fact| seen.note(fact));
            self.seen = Rc::new(seen);
        }
    }
}

impl Seen {
    fn note(&mut self, fact: &Rc<Fact>) {
        match &**fact {
            NotNegative(sum) => note(&mut self.sums, sum.clone(), 0),
            Zero(sum) => {
                note(&mut self.sums, sum.clone(), 0);
                note(&mut self.sums, sum.opposite(), 0);
            }
            Any(_) => {
                self.choices.insert(fact.clone());
            }
            _ => {}
        }
    }

    /// `fact`, without what is known in it already.
    fn settle(&self, fact: &Fact, bounds: &[[Option<i128>; 2]]) -> Fact {
        let has = |sum: &Sum| is_told(&self.sums, bounds, sum).is_some();
        let denies = |sum: &Sum| is_denied(&self.sums, bounds, sum).is_some();
        let settle = |fact: &Rc<Fact>| self.settle(fact, bounds);
        match fact {
            True => True,
            False => False,
            NotNegative(sum) => match (has(sum), denies(sum)) {
                (true, _) => True,
                (_, true) => False,
                _ => fact.clone(),
            },
            Zero(sum) => {
                let opposite = sum.opposite();
                if denies(sum) || denies(&opposite) {
                    False
                } else if has(sum) && has(&opposite) {
                    True
                } else {
                    fact.clone()
                }
            }
            All(facts) => Fact::all(facts.iter().map(settle)),
            Any(facts) => match self.choices.contains(fact) {
                true => True,
                false => Fact::any(facts.iter().map(settle)),
            },
        }
    }
}

/// Which sides of choices something follows from: bit n is for the side taken
/// at depth n.
type Sides = u64;

/// Sums that are each 0 or more: by its terms, the least constant.
type Sums = HashMap<Terms, (i128, Sides)>;

/// The terms of a sum that is in several places.
type Terms = Rc<[(Unknown, i128)]>;

/// Put in `sums` that `sum` is 0 or more.
fn note(sums: &mut Sums, sum: Sum, from: Sides) {
    let sum = sum.tight();
    match sums.get_mut(&sum.terms[..]) {
        Some(least) if sum.constant < least.0 => *least = (sum.constant, from),
        Some(_) => {}
        None => drop(sums.insert(sum.terms.into(), (sum.constant, from))),
    }
}

/// What it follows from, if `sums` say at a glance that `sum` is 0 or more:
/// one of them does, or what they, or `bounds`, say of each of its unknowns.
fn is_told(sums: &Sums, bounds: &[[Option<i128>; 2]], sum: &Sum) -> Option<Sides> {
    let sum = sum.clone().tight();
    if let Some((c, from)) = sums.get(&sum.terms[..])
        && *c <= sum.constant
    {
        return Some(*from);
    }
    let (mut least, mut all) = (sum.constant, 0);
    for (x, n) in &sum.terms {
        // x + c >= 0, or -x + c >= 0.
        let bound = bounds.get(*x as usize).and_then(|[least, most]| match *n > 0 {
            true => least.map(|n| -n),
            false => *most,
        });
        let told = sums.get(&[(*x, n.signum())][..]).copied();
        let (c, from) = told.into_iter().chain(bound.map(|c| (c, 0))).min()?;
        least = least.checked_sub(c.checked_mul(n.abs())?)?;
        all |= from;
    }
    (least >= 0).then_some(all)
}

/// The same for that `sum` is less than 0.
fn is_denied(sums: &Sums, bounds: &[[Option<i128>; 2]], sum: &Sum) -> Option<Sides> {
    let mut below = sum.opposite();
    below.constant -= 1;
    is_told(sums, bounds, &below)
}

/// The unknowns made so far.
#[derive(Debug, Default)]
pub struct Unknowns {
    bounds: Bounds,
    /// What makes each what it is: that it is the smaller of two others, say.
    /// There always are numbers this is true of, whatever the others are, so
    /// that nothing false follows from it.
    facts: Vec<Vec<Rc<Fact>>>,
}

/// How many sums a proof may look at, in all its cases together.
pub const WORK: usize = 2_000;
/// The same, for what a check is left out for.
pub const HARD_WORK: usize = 100_000;
/// How many sums it may have at once.
const CROWD: usize = 600;
/// How many choices it may be into at once, fewer than there are bits in
/// Sides.
const DEEPEST: u32 = 40;

impl Unknowns {
    /// How many there are.
    pub fn count(&self) -> Unknown {
        self.facts.len() as Unknown
    }

    /// One more, between `least` and `most`.
    pub fn new_between(&mut self, least: Option<i128>, most: Option<i128>) -> Unknown {
        self.bounds.borrow_mut().push([least, most]);
        self.facts.push(Vec::new());
        (self.facts.len() - 1) as Unknown
    }

    /// The least and the most that `sum` can be wherever it is met, if it is a
    /// number or an unknown.
    pub fn bounds(&self, sum: &Sum) -> [Option<i128>; 2] {
        match &sum.terms[..] {
            [] => [Some(sum.constant); 2],
            [(x, 1)] if sum.constant == 0 => self.bounds.borrow()[*x as usize],
            _ => [None; 2],
        }
    }

    /// Nothing known yet, but for what is true of these wherever they are met.
    pub fn nothing(&self) -> Facts {
        Facts {
            bounds: self.bounds.clone(),
            ..Facts::default()
        }
    }

    /// Say what makes `x` what it is.
    pub fn define(&mut self, x: Unknown, fact: Fact) {
        if fact != True {
            self.facts[x as usize].push(Rc::new(fact));
        }
    }

    /// Whether `goal` is sure to be true if all of `facts` are.
    pub fn follows(&self, facts: &[Rc<Fact>], goal: &Fact, mut work: usize) -> bool {
        match goal {
            True => return true,
            // Each on its own is less to look at.
            All(goals) => return goals.iter().all(|goal| self.follows(facts, goal, work)),
            _ => {}
        }
        let opposite = goal.not();
        let mut known = Known::default();
        known.say(&opposite, 0);
        for fact in self.relevant(facts, &opposite) {
            known.say(&fact, 0);
        }
        known.impossible(&mut work, 0).is_some()
    }

    /// Those of `facts`, and what is true of their unknowns, that can say
    /// something about `goal`: the ones that share an unknown with it, or
    /// with another of these.
    fn relevant(&self, facts: &[Rc<Fact>], goal: &Fact) -> Vec<Rc<Fact>> {
        // The facts that say something of each unknown: the place in `links` of
        // the latest, which has that of the one before.
        const NONE: usize = usize::MAX;
        let mut last = vec![NONE; self.facts.len()];
        let mut links: Vec<(usize, usize)> = Vec::with_capacity(facts.len() * 4);
        for (i, fact) in facts.iter().enumerate() {
            if **fact == False {
                return vec![fact.clone()];
            }
            fact.unknowns(&mut |x| {
                let last = &mut last[x as usize];
                if links.get(*last).is_none_or(|(at, _)| *at != i) {
                    links.push((i, *last));
                    *last = links.len() - 1;
                }
            });
        }
        let mut out: Vec<Rc<Fact>> = Vec::new();
        let mut taken = vec![false; facts.len()];
        let mut seen = vec![false; self.facts.len()];
        let mut next: VecDeque<Unknown> = VecDeque::new();
        let mut see = |x: Unknown| {
            if !std::mem::replace(&mut seen[x as usize], true) {
                next.push_back(x);
            }
        };
        goal.unknowns(&mut see);
        // Only whether they can all be true.
        if matches!(goal, True | False) {
            facts.iter().for_each(|fact| fact.unknowns(&mut see));
        }
        while let Some(x) = next.pop_front() {
            let [least, most] = self.bounds.borrow()[x as usize];
            let one = |by: i128, constant: i128| {
                Rc::new(NotNegative(Sum {
                    terms: vec![(x, by)],
                    constant,
                }))
            };
            out.extend(least.map(|n| one(1, -n)));
            out.extend(most.map(|n| one(-1, n)));
            let mut take = |fact: &Rc<Fact>| {
                fact.unknowns(&mut |y| {
                    if !std::mem::replace(&mut seen[y as usize], true) {
                        next.push_back(y);
                    }
                });
                out.push(fact.clone());
            };
            self.facts[x as usize].iter().for_each(&mut take);
            // The latest are the likeliest to help.
            let mut at = last[x as usize];
            while let Some((i, before)) = links.get(at) {
                if !std::mem::replace(&mut taken[*i], true) {
                    take(&facts[*i]);
                }
                at = *before;
            }
        }
        out
    }
}

/// What one case of a proof takes to be true, and which sides each part of it
/// is from.
#[derive(Debug, Clone, Default)]
struct Known {
    sums: Sums,
    /// Those that are 0, not yet used.
    zeros: Vec<(Sum, Sides)>,
    /// What those that were used say some unknowns are. The sums are without
    /// these unknowns.
    is: HashMap<Unknown, Sum>,
    is_from: HashMap<Unknown, Sides>,
    /// One of each of these is true.
    choices: Vec<(Rc<Vec<Rc<Fact>>>, Sides)>,
    contradiction: Option<Sides>,
}

impl Known {
    fn say(&mut self, fact: &Fact, from: Sides) {
        match fact {
            True => {}
            False => self.contradict(from),
            NotNegative(sum) => self.not_negative(sum.clone(), from),
            Zero(sum) => self.zeros.push((sum.clone(), from)),
            All(facts) => facts.iter().for_each(|fact| self.say(fact, from)),
            Any(facts) => self.choices.push((Rc::new(facts.clone()), from)),
        }
    }

    fn contradict(&mut self, from: Sides) {
        self.contradiction.get_or_insert(from);
    }

    /// `sum >= 0`.
    fn not_negative(&mut self, sum: Sum, from: Sides) {
        if !sum.terms.is_empty() {
            note(&mut self.sums, sum, from);
        } else if sum.constant < 0 {
            self.contradict(from);
        }
    }

    /// Take out the sums that `x` is in.
    fn take(&mut self, x: Unknown) -> Vec<(Sum, Sides)> {
        let has = |terms: &Terms| terms.binary_search_by_key(&x, |t| t.0).is_ok();
        let taken = self.sums.extract_if(|terms, _| has(terms));
        taken
            .map(|(terms, (constant, from))| {
                (
                    Sum {
                        terms: terms.to_vec(),
                        constant,
                    },
                    from,
                )
            })
            .collect()
    }

    /// Put `with` for `x` in the sums, or leave out what gets too big.
    fn put(&mut self, x: Unknown, with: Sum, by: Sides) {
        let with = HashMap::from_iter([(x, with)]);
        for (sum, from) in self.take(x) {
            if let Some(sum) = sum.replace(&with) {
                self.not_negative(sum, from | by);
            }
        }
        for (y, sum) in &mut self.is {
            if sum.count(x) != 0
                && let Some(less) = sum.replace(&with)
            {
                *sum = less;
                *self.is_from.entry(*y).or_default() |= by;
            }
        }
        self.is.extend(with);
        self.is_from.insert(x, by);
    }

    /// `fact` as the sums tell it, and what that follows from. None if it
    /// cannot be told so.
    fn told(&self, fact: &Fact) -> Option<(Fact, Sides)> {
        let mut from = 0;
        fact.unknowns(&mut |x| from |= self.is_from.get(&x).copied().unwrap_or(0));
        Some((fact.replace(&self.is)?, from))
    }

    /// Use up the sums that are 0: each says what one of its unknowns is.
    fn use_zeros(&mut self, work: &mut usize) {
        while let Some((sum, mut from)) = self.zeros.pop() {
            if self.contradiction.is_some() || *work == 0 {
                return;
            }
            *work -= 1;
            for (x, _) in &sum.terms {
                from |= self.is_from.get(x).copied().unwrap_or(0);
            }
            let Some(sum) = sum.replace(&self.is) else {
                continue;
            };
            let by = sum.terms.iter().fold(0, |d, (_, n)| divisor(d, *n));
            if by == 0 && sum.constant == 0 {
                continue;
            }
            if by == 0 || sum.constant % by != 0 {
                return self.contradict(from);
            }
            let sum = Sum {
                terms: sum.terms.iter().map(|(x, n)| (*x, n / by)).collect(),
                constant: sum.constant / by,
            };
            match sum.terms.iter().find(|(_, n)| n.abs() == 1).copied() {
                Some((x, _)) => {
                    if let Some(is) = sum.gives(x) {
                        self.put(x, is, from);
                    }
                }
                None => {
                    self.not_negative(sum.opposite(), from);
                    self.not_negative(sum, from);
                }
            }
        }
    }

    /// Whether this cannot all be true, and which sides that follows from.
    ///
    /// It looks for numbers that suit the sums. Only the choices that they do
    /// not suit matter: what those say is added, until nothing suits, or the
    /// numbers suit all there is.
    fn impossible(mut self, work: &mut usize, depth: u32) -> Option<Sides> {
        let (choice, mut all) = loop {
            self.use_zeros(work);
            if self.contradiction.is_some() {
                return self.contradiction;
            }
            let numbers = match self.eliminate(work) {
                Solved::Impossible(from) => return Some(from),
                Solved::Suit(mut numbers) => {
                    let rest = self
                        .is
                        .iter()
                        .map(|(x, sum)| (*x, value(&sum.terms, sum.constant, &numbers)));
                    let rest: Vec<(Unknown, f64)> = rest.collect();
                    numbers.extend(rest);
                    Some(numbers)
                }
                Solved::Unclear => None,
            };
            if *work == 0 {
                return None;
            }
            // Of those with more than one side left, the one with the fewest.
            let mut best: Option<(Vec<Rc<Fact>>, Sides)> = None;
            let mut more = false;
            for (choice, mut from) in std::mem::take(&mut self.choices) {
                let suits = |numbers| choice.iter().any(|side| is_so(side, numbers));
                if numbers.as_ref().is_some_and(suits) {
                    self.choices.push((choice, from));
                    continue;
                }
                *work = work.saturating_sub(choice.len());
                let mut left: Vec<Rc<Fact>> = Vec::new();
                let mut known = false;
                for side in choice.iter() {
                    // A choice is of no use if it cannot be told in full.
                    let Some((side, by)) = self.told(side) else {
                        known = true;
                        break;
                    };
                    from |= by;
                    match self.denies(&side) {
                        Some(by) => from |= by,
                        None => {
                            known |= self.has(&side);
                            left.push(Rc::new(side));
                        }
                    }
                }
                match &left[..] {
                    _ if known => {}
                    [] => return Some(from),
                    [only] => {
                        self.say(only, from);
                        more = true;
                    }
                    _ => {
                        let fewer = best.as_ref().is_none_or(|(best, _)| left.len() < best.len());
                        let other = if fewer {
                            best.replace((left, from))
                        } else {
                            Some((left, from))
                        };
                        self.choices
                            .extend(other.map(|(sides, from)| (Rc::new(sides), from)));
                    }
                }
            }
            if !more {
                break best?;
            }
            self.choices
                .extend(best.map(|(sides, from)| (Rc::new(sides), from)));
        };
        if depth >= DEEPEST {
            return None;
        }
        let here = 1 << depth;
        for side in &choice {
            let mut case = self.clone();
            case.say(side, all | here);
            let from = case.impossible(work, depth + 1)?;
            if from & here == 0 {
                // It is impossible whichever side is true.
                return Some(from);
            }
            all |= from & !here;
        }
        Some(all)
    }

    /// What it follows from, if the sums say at a glance that `fact` is false.
    fn denies(&self, fact: &Fact) -> Option<Sides> {
        let denied = |sum: &Sum| is_denied(&self.sums, &[], sum);
        match fact {
            False => Some(0),
            True => None,
            NotNegative(sum) => denied(sum),
            Zero(sum) => denied(sum).or_else(|| denied(&sum.opposite())),
            All(facts) => facts.iter().find_map(|fact| self.denies(fact)),
            Any(facts) => facts
                .iter()
                .try_fold(0, |all, fact| Some(all | self.denies(fact)?)),
        }
    }

    /// Whether they say that `fact` is true.
    fn has(&self, fact: &Fact) -> bool {
        let told = |sum: &Sum| is_told(&self.sums, &[], sum).is_some();
        match fact {
            True => true,
            False => false,
            NotNegative(sum) => told(sum),
            Zero(sum) => told(sum) && told(&sum.opposite()),
            All(facts) => facts.iter().all(|fact| self.has(fact)),
            Any(facts) => facts.iter().any(|fact| self.has(fact)),
        }
    }

    /// Whether the sums alone can all be 0 or more.
    fn eliminate(&self, work: &mut usize) -> Solved {
        let mut table = Table::default();
        for (terms, (constant, from)) in &self.sums {
            table.add(terms.clone(), *constant, *from);
        }
        // Each unknown taken out, with what bounds it from below and above.
        let mut out: Vec<(Unknown, Bounding, Bounding)> = Vec::new();
        let mut sum = Sum::default();
        while let Some(x) = table.next() {
            let (up, down): (Bounding, Bounding) =
                table.take(x).into_iter().partition(|row| row.count(x) > 0);
            for a in &up {
                for b in &down {
                    if *work == 0 || table.count > CROWD {
                        return Solved::Unclear;
                    }
                    *work -= 1;
                    let (n, m) = (a.count(x), -b.count(x));
                    let by = divisor(n, m);
                    // m * a + n * b, which has no x.
                    if !sum.join([(m / by, a), (n / by, b)]) {
                        continue;
                    }
                    let from = a.from | b.from;
                    if !sum.terms.is_empty() {
                        table.note(&sum, from);
                    } else if sum.constant < 0 {
                        return Solved::Impossible(from);
                    }
                }
            }
            out.push((x, up, down));
        }
        Solved::Suit(suiting(&out))
    }
}

/// A sum that is 0 or more, and which sides that is from.
#[derive(Debug, Clone)]
struct Row {
    terms: Terms,
    constant: i128,
    from: Sides,
}

impl Row {
    /// How many times it has `x`.
    fn count(&self, x: Unknown) -> i128 {
        count(&self.terms, x)
    }
}

/// Sums that are each 0 or more, to take one unknown out of after the other.
#[derive(Debug, Default)]
struct Table {
    /// None where one was taken out.
    rows: Vec<Option<Row>>,
    /// How many there are.
    count: usize,
    /// Where each is, by its terms.
    places: HashMap<Terms, usize>,
    /// The place in `unknowns` of each.
    known: HashMap<Unknown, usize>,
    unknowns: Vec<Column>,
}

/// Where an unknown of a [`Table`] is.
#[derive(Debug)]
struct Column {
    x: Unknown,
    /// The rows that have it, and those that had it and were taken out.
    rows: Vec<usize>,
    /// How many have it more and less than 0 times.
    up: usize,
    down: usize,
}

impl Table {
    fn add(&mut self, terms: Terms, constant: i128, from: Sides) {
        let place = self.rows.len();
        for (x, n) in &*terms {
            let i = *self.known.entry(*x).or_insert_with(|| {
                self.unknowns.push(Column {
                    x: *x,
                    rows: Vec::new(),
                    up: 0,
                    down: 0,
                });
                self.unknowns.len() - 1
            });
            let column = &mut self.unknowns[i];
            column.rows.push(place);
            *if *n > 0 { &mut column.up } else { &mut column.down } += 1;
        }
        self.places.insert(terms.clone(), place);
        self.rows.push(Some(Row {
            terms,
            constant,
            from,
        }));
        self.count += 1;
    }

    /// Put in that `sum` is 0 or more.
    fn note(&mut self, sum: &Sum, from: Sides) {
        let place = self.places.get(&sum.terms[..]);
        match place.and_then(|place| self.rows[*place].as_mut()) {
            Some(row) if sum.constant < row.constant => (row.constant, row.from) = (sum.constant, from),
            Some(_) => {}
            None => self.add(sum.terms[..].into(), sum.constant, from),
        }
    }

    /// The unknown to take out next: the one that leaves the fewest sums.
    fn next(&self) -> Option<Unknown> {
        let there = self.unknowns.iter().filter(|column| column.up + column.down > 0);
        let next = there.min_by_key(|column| {
            let (up, down) = (column.up as i64, column.down as i64);
            (up * down - (up + down), column.x)
        });
        next.map(|column| column.x)
    }

    /// Take out the sums that `x` is in.
    fn take(&mut self, x: Unknown) -> Bounding {
        let places = std::mem::take(&mut self.unknowns[self.known[&x]].rows);
        let rows: Bounding = places
            .into_iter()
            .filter_map(|place| self.rows[place].take())
            .collect();
        for row in &rows {
            self.places.remove(&row.terms);
            for (x, n) in &*row.terms {
                let column = &mut self.unknowns[self.known[x]];
                *if *n > 0 { &mut column.up } else { &mut column.down } -= 1;
            }
        }
        self.count -= rows.len();
        rows
    }
}

/// Sums that say how large an unknown is at least, or at most.
type Bounding = Vec<Row>;

/// What is known of sums that all are 0 or more.
enum Solved {
    Impossible(Sides),
    /// These numbers for the unknowns make it so, but for rounding.
    Suit(HashMap<Unknown, f64>),
    Unclear,
}

/// Numbers for the unknowns of `out`, the last one taken out first: each as
/// near to 0 as its bounds let it, and whole if there is a whole one.
fn suiting(out: &[(Unknown, Bounding, Bounding)]) -> HashMap<Unknown, f64> {
    let mut numbers = HashMap::default();
    for (x, up, down) in out.iter().rev() {
        let bound = |row: &Row| -value(&row.terms, row.constant, &numbers) / row.count(*x) as f64;
        let least = up.iter().map(bound).fold(f64::NEG_INFINITY, f64::max);
        let most = down.iter().map(bound).fold(f64::INFINITY, f64::min);
        let whole = if least > 0.0 {
            least.ceil()
        } else {
            most.min(0.0).floor()
        };
        numbers.insert(*x, if whole > most { least } else { whole });
    }
    numbers
}

/// What a sum is with these numbers, and 0 for any other unknown.
fn value(terms: &[(Unknown, i128)], constant: i128, numbers: &HashMap<Unknown, f64>) -> f64 {
    let one = |(x, n): &(Unknown, i128)| numbers.get(x).unwrap_or(&0.0) * *n as f64;
    terms.iter().map(one).sum::<f64>() + constant as f64
}

/// How far off `value` may be: not at all with small numbers, but the least and
/// the most Int are too large for an f64 to tell them from the next number.
fn rounded(sum: &Sum, numbers: &HashMap<Unknown, f64>) -> f64 {
    let one = |(x, n): &(Unknown, i128)| (numbers.get(x).unwrap_or(&0.0) * *n as f64).abs();
    let size = sum.terms.iter().map(one).sum::<f64>() + (sum.constant as f64).abs();
    if size < (1_u64 << 50) as f64 {
        0.0
    } else {
        size * f64::EPSILON * 8.0
    }
}

/// Whether `fact` is sure to be true with these numbers.
fn is_so(fact: &Fact, numbers: &HashMap<Unknown, f64>) -> bool {
    match fact {
        True => true,
        False => false,
        NotNegative(sum) => value(&sum.terms, sum.constant, numbers) >= rounded(sum, numbers),
        Zero(sum) => value(&sum.terms, sum.constant, numbers) == 0.0 && rounded(sum, numbers) == 0.0,
        All(facts) => facts.iter().all(|fact| is_so(fact, numbers)),
        Any(facts) => facts.iter().any(|fact| is_so(fact, numbers)),
    }
}

/// The greatest common divisor, not negative.
pub fn divisor(a: i128, b: i128) -> i128 {
    let (mut a, mut b) = (a.abs(), b.abs());
    while b != 0 {
        (a, b) = (b, a % b);
    }
    a
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Given {
        unknowns: Unknowns,
        facts: Vec<Rc<Fact>>,
    }

    /// `n` unknowns, and nothing known.
    fn given(n: u32) -> Given {
        let mut unknowns = Unknowns::default();
        (0..n).for_each(|_| {
            unknowns.new_between(None, None);
        });
        Given {
            unknowns,
            facts: Vec::new(),
        }
    }

    fn sum<const N: usize>(terms: [(Unknown, i128); N], constant: i128) -> Sum {
        Sum {
            terms: terms.to_vec(),
            constant,
        }
    }

    impl Given {
        fn known(mut self, fact: Fact) -> Given {
            self.facts.push(Rc::new(fact));
            self
        }

        fn proves(&self, goal: &Fact) -> bool {
            self.unknowns.follows(&self.facts, goal, WORK)
        }
    }

    #[test]
    fn chains_of_comparisons() {
        // a <= b, b < c.
        let given = given(3)
            .known(NotNegative(sum([(0, -1), (1, 1)], 0)))
            .known(NotNegative(sum([(1, -1), (2, 1)], -1)));
        assert!(given.proves(&NotNegative(sum([(0, -1), (2, 1)], -1))));
        assert!(!given.proves(&NotNegative(sum([(0, -1), (2, 1)], -2))));
    }

    #[test]
    fn whole_numbers_have_nothing_between_them() {
        // 0 < 512 * a + r < 512 and r = 0 cannot be.
        let given = given(1);
        let between = Fact::both(
            NotNegative(sum([(0, 512)], -1)),
            NotNegative(sum([(0, -512)], 511)),
        );
        assert!(given.proves(&between.not()));
        // 2 * a = 2 * b + 1 cannot be either.
        assert!(!given.proves(&False));
        let odd = super::tests::given(2);
        assert!(odd.proves(&Zero(sum([(0, 2), (1, -2)], -1)).not()));
    }

    #[test]
    fn either_way() {
        // a = 1 or a = 3, so a is not 2 and is at most 3.
        let given = given(1).known(Any(vec![
            Rc::new(Zero(sum([(0, 1)], -1))),
            Rc::new(Zero(sum([(0, 1)], -3))),
        ]));
        assert!(given.proves(&Zero(sum([(0, 1)], -2)).not()));
        assert!(given.proves(&NotNegative(sum([(0, -1)], 3))));
        assert!(!given.proves(&NotNegative(sum([(0, -1)], 2))));
    }

    /// Whatever it says follows is so for every choice of small numbers, and
    /// it finds nearly all of what is.
    #[test]
    fn nothing_false_follows() {
        let mut seed = 7u64;
        let mut next = |n: u64| {
            seed = seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (seed >> 33) % n
        };
        let mut fact = |depth: u32| {
            fn make(next: &mut impl FnMut(u64) -> u64, depth: u32) -> Fact {
                match next(if depth == 0 { 2 } else { 4 }) {
                    2 => Fact::both(make(next, depth - 1), make(next, depth - 1)),
                    3 => Fact::either(make(next, depth - 1), make(next, depth - 1)),
                    kind => {
                        let mut out = Sum::number(next(9) as i128 - 4);
                        for x in 0..3 {
                            out = out.plus(next(5) as i128 - 2, &Sum::unknown(x)).unwrap();
                        }
                        let zero = Sum::default();
                        match kind {
                            0 => Fact::at_least(&out, &zero).unwrap(),
                            _ => Fact::same(&out, &zero).unwrap(),
                        }
                    }
                }
            }
            make(&mut next, depth)
        };
        fn holds(fact: &Fact, at: &[i128; 3]) -> bool {
            let value =
                |sum: &Sum| sum.terms.iter().map(|(x, n)| at[*x as usize] * n).sum::<i128>() + sum.constant;
            match fact {
                True => true,
                False => false,
                NotNegative(sum) => value(sum) >= 0,
                Zero(sum) => value(sum) == 0,
                All(facts) => facts.iter().all(|f| holds(f, at)),
                Any(facts) => facts.iter().any(|f| holds(f, at)),
            }
        }
        let mut unknowns = Unknowns::default();
        (0..3).for_each(|_| {
            unknowns.new_between(Some(-4), Some(4));
        });
        let all: Vec<[i128; 3]> = (0..729).map(|i| [i % 9 - 4, i / 9 % 9 - 4, i / 81 - 4]).collect();
        let (mut proved, mut missed) = (0, 0);
        for _ in 0..3000 {
            let known: Vec<Rc<Fact>> = (0..3).map(|_| Rc::new(fact(1))).collect();
            let goal = fact(1);
            let so = all
                .iter()
                .all(|at| !known.iter().all(|f| holds(f, at)) || holds(&goal, at));
            match (unknowns.follows(&known, &goal, WORK), so) {
                (true, true) => proved += 1,
                (true, false) => panic!("{goal:?} does not follow from {known:?}"),
                (false, true) => missed += 1,
                (false, false) => {}
            }
        }
        // It leaves out facts about other unknowns, which can be at odds.
        assert!(
            proved > 500 && missed * 4 < proved,
            "{proved} proved, {missed} missed"
        );
    }
}
