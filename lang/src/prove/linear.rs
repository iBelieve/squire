//! The arithmetic of the prover: sums of whole numbers, what is known of
//! them, and whether something follows from that.
//!
//! A [`Sum`] is `3 * a - b + 7`, over unknowns. What is known is a
//! [`Fact`]: that a sum is not negative, or is zero, or several of those
//! joined by and and or. A Bool is an unknown that is 0 or 1. To prove a
//! fact, [`Unknowns::follows`] takes its opposite along with what is known,
//! and looks for a contradiction: it eliminates one unknown after the other
//! (Fourier and Motzkin's way), rounding to whole numbers as it goes, and
//! tries each side of an `or` in turn. It gives up past a fixed amount of
//! work. So "yes" is certain, and "no" only means that it found no proof.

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

    /// How many times it has `x`.
    fn count(&self, x: Unknown) -> i128 {
        match self.terms.binary_search_by_key(&x, |t| t.0) {
            Ok(i) => self.terms[i].1,
            Err(_) => 0,
        }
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
#[derive(Debug, Clone, PartialEq)]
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

/// What is true of an unknown wherever it is met.
#[derive(Debug, Clone, Default)]
struct About {
    least: Option<i128>,
    most: Option<i128>,
    /// What makes it what it is: that it is the smaller of two others, say.
    /// There always are numbers this is true of, whatever the others are, so
    /// that nothing false follows from it.
    facts: Vec<Rc<Fact>>,
}

/// The unknowns made so far.
#[derive(Debug, Default)]
pub struct Unknowns {
    all: Vec<About>,
}

/// How many sums a proof may look at, in all its cases together.
const WORK: usize = 8_000;
/// How many sums it may have at once.
const CROWD: usize = 600;
/// How many facts it takes along, those about the same unknowns first.
const MANY_FACTS: usize = 160;

impl Unknowns {
    /// How many there are.
    pub fn count(&self) -> Unknown {
        self.all.len() as Unknown
    }

    /// One more, between `least` and `most`.
    pub fn new_between(&mut self, least: Option<i128>, most: Option<i128>) -> Unknown {
        self.all.push(About {
            least,
            most,
            facts: Vec::new(),
        });
        (self.all.len() - 1) as Unknown
    }

    /// Say what makes `x` what it is.
    pub fn define(&mut self, x: Unknown, fact: Fact) {
        if fact != True {
            self.all[x as usize].facts.push(Rc::new(fact));
        }
    }

    /// Whether `goal` is sure to be true if all of `facts` are.
    pub fn follows(&self, facts: &[Rc<Fact>], goal: &Fact) -> bool {
        match goal {
            True => return true,
            // Each on its own is less to look at.
            All(goals) => return goals.iter().all(|goal| self.follows(facts, goal)),
            _ => {}
        }
        let opposite = goal.not();
        let mut known = Known::default();
        known.say(&opposite);
        for fact in self.relevant(facts, &opposite) {
            known.say(&fact);
        }
        let mut work = WORK;
        known.impossible(&mut work, 0)
    }

    /// Those of `facts`, and what is true of their unknowns, that can say
    /// something about `goal`: the ones that share an unknown with it, or
    /// with another of these.
    fn relevant(&self, facts: &[Rc<Fact>], goal: &Fact) -> Vec<Rc<Fact>> {
        let mut by_unknown: HashMap<Unknown, Vec<usize>> = HashMap::default();
        for (i, fact) in facts.iter().enumerate() {
            fact.unknowns(&mut |x| {
                let at = by_unknown.entry(x).or_default();
                if at.last() != Some(&i) {
                    at.push(i);
                }
            });
            if **fact == False {
                return vec![fact.clone()];
            }
        }
        let mut out: Vec<Rc<Fact>> = Vec::new();
        let mut taken = vec![false; facts.len()];
        let mut seen: HashSet<Unknown> = HashSet::default();
        let mut next: VecDeque<Unknown> = VecDeque::new();
        goal.unknowns(&mut |x| {
            if seen.insert(x) {
                next.push_back(x);
            }
        });
        while let Some(x) = next.pop_front() {
            let about = &self.all[x as usize];
            let one = |by: i128, constant: i128| {
                Rc::new(NotNegative(Sum {
                    terms: vec![(x, by)],
                    constant,
                }))
            };
            out.extend(about.least.map(|n| one(1, -n)));
            out.extend(about.most.map(|n| one(-1, n)));
            if out.len() > MANY_FACTS {
                continue;
            }
            let mut take = |fact: &Rc<Fact>| {
                fact.unknowns(&mut |y| {
                    if seen.insert(y) {
                        next.push_back(y);
                    }
                });
                out.push(fact.clone());
            };
            about.facts.iter().for_each(&mut take);
            // The latest are the likeliest to help.
            for i in by_unknown.get(&x).into_iter().flatten().rev() {
                if !std::mem::replace(&mut taken[*i], true) {
                    take(&facts[*i]);
                }
            }
        }
        out
    }
}

/// What one case of a proof takes to be true.
#[derive(Debug, Clone, Default)]
struct Known {
    /// Each of these sums is 0 or more: by its terms, the least constant.
    sums: HashMap<Vec<(Unknown, i128)>, i128>,
    /// Those that are 0, not yet used.
    zeros: Vec<Sum>,
    /// One of each of these is true.
    choices: Vec<Vec<Rc<Fact>>>,
    contradiction: bool,
}

impl Known {
    fn say(&mut self, fact: &Fact) {
        match fact {
            True => {}
            False => self.contradiction = true,
            NotNegative(sum) => self.not_negative(sum.clone()),
            Zero(sum) => self.zeros.push(sum.clone()),
            All(facts) => facts.iter().for_each(|fact| self.say(fact)),
            Any(facts) => self.choices.push(facts.clone()),
        }
    }

    /// `sum >= 0`, made as tight as it is for whole numbers: `2 * x >= 1` is
    /// `x >= 1`.
    fn not_negative(&mut self, mut sum: Sum) {
        let by = sum.terms.iter().fold(0, |d, (_, n)| divisor(d, *n));
        if by == 0 {
            self.contradiction |= sum.constant < 0;
            return;
        }
        if by > 1 {
            sum.terms.iter_mut().for_each(|(_, n)| *n /= by);
            sum.constant = sum.constant.div_euclid(by);
        }
        let least = self.sums.entry(sum.terms).or_insert(sum.constant);
        *least = (*least).min(sum.constant);
    }

    /// Take out the sums that `x` is in.
    fn take(&mut self, x: Unknown) -> Vec<Sum> {
        let has = |terms: &Vec<(Unknown, i128)>| terms.binary_search_by_key(&x, |t| t.0).is_ok();
        let taken = self.sums.extract_if(|terms, _| has(terms));
        taken.map(|(terms, constant)| Sum { terms, constant }).collect()
    }

    /// Put `with` for `x` in everything, or leave out what gets too big.
    fn put(&mut self, x: Unknown, with: &Sum, work: &mut usize) {
        let with = HashMap::from_iter([(x, with.clone())]);
        for sum in self.take(x) {
            if let Some(sum) = sum.replace(&with) {
                self.not_negative(sum);
            }
        }
        let zeros = std::mem::take(&mut self.zeros);
        self.zeros = zeros.iter().filter_map(|sum| sum.replace(&with)).collect();
        for choice in std::mem::take(&mut self.choices) {
            let (mut has, mut size) = (false, 0);
            for fact in &choice {
                fact.unknowns(&mut |y| {
                    has |= x == y;
                    size += 1;
                });
            }
            // Looking through it costs about as much as a few sums.
            *work = work.saturating_sub(size / 16);
            if !has {
                self.choices.push(choice);
                continue;
            }
            // A choice is of no use if it cannot be told in full.
            let choice: Option<Vec<Fact>> = choice.iter().map(|fact| fact.replace(&with)).collect();
            if let Some(choice) = choice {
                self.say(&Fact::any(choice));
            }
        }
    }

    /// Use up the sums that are 0: each says what one of its unknowns is.
    fn use_zeros(&mut self, work: &mut usize) {
        while let Some(sum) = self.zeros.pop() {
            if self.contradiction || *work == 0 {
                return;
            }
            let by = sum.terms.iter().fold(0, |d, (_, n)| divisor(d, *n));
            if by == 0 {
                self.contradiction |= sum.constant != 0;
                continue;
            }
            if sum.constant % by != 0 {
                self.contradiction = true;
                return;
            }
            let sum = Sum {
                terms: sum.terms.iter().map(|(x, n)| (*x, n / by)).collect(),
                constant: sum.constant / by,
            };
            match sum.terms.iter().find(|(_, n)| n.abs() == 1).copied() {
                Some((x, n)) => {
                    // n * x + rest = 0, so x = -n * rest.
                    let rest = Sum {
                        terms: sum.terms.iter().filter(|(y, _)| *y != x).copied().collect(),
                        constant: sum.constant,
                    };
                    if let Some(is) = rest.times(-n) {
                        self.put(x, &is, work);
                    }
                }
                None => {
                    if let Some(less) = sum.times(-1) {
                        self.not_negative(less);
                    }
                    self.not_negative(sum);
                }
            }
        }
    }

    /// Whether this cannot all be true.
    fn impossible(mut self, work: &mut usize, depth: u32) -> bool {
        // Settle the choices with one side left before trying any.
        loop {
            self.use_zeros(work);
            if self.contradiction {
                return true;
            }
            if *work == 0 {
                return false;
            }
            let before = self.choices.len();
            for choice in std::mem::take(&mut self.choices) {
                *work = work.saturating_sub(choice.len());
                let left: Vec<Rc<Fact>> = choice.iter().filter(|f| !self.denies(f)).cloned().collect();
                match &left[..] {
                    [] => return true,
                    [only] => self.say(only),
                    _ if left.iter().any(|f| self.has(f)) => {}
                    _ => self.choices.push(left),
                }
            }
            if self.choices.len() == before && self.zeros.is_empty() {
                break;
            }
        }
        if self.contradiction || self.eliminate(work) {
            return true;
        }
        if *work == 0 || depth > 12 {
            return false;
        }
        // Then each side of one of them: of the one with the fewest, whose
        // unknowns the rest is about.
        let Some(i) = (0..self.choices.len()).min_by_key(|i| self.choices[*i].len()) else {
            return false;
        };
        let choice = self.choices.swap_remove(i);
        choice.iter().all(|side| {
            let mut case = self.clone();
            case.say(side);
            case.impossible(work, depth + 1)
        })
    }

    /// Whether one of the sums says that `fact` is false.
    fn denies(&self, fact: &Fact) -> bool {
        match fact {
            False => true,
            NotNegative(sum) => {
                // -sum >= c with c > 0.
                let opposite: Vec<_> = sum.terms.iter().map(|(x, n)| (*x, -n)).collect();
                self.sums
                    .get(&opposite)
                    .is_some_and(|constant| constant + sum.constant < 0)
            }
            Zero(sum) => {
                let below = |by: i128| {
                    let terms = sum.terms.iter().map(|(x, n)| (*x, n * by)).collect();
                    NotNegative(Sum {
                        terms,
                        constant: sum.constant * by,
                    })
                };
                self.denies(&below(1)) || self.denies(&below(-1))
            }
            All(facts) => facts.iter().any(|fact| self.denies(fact)),
            Any(facts) => facts.iter().all(|fact| self.denies(fact)),
            True => false,
        }
    }

    /// Whether one of the sums says that `fact` is true.
    fn has(&self, fact: &Fact) -> bool {
        match fact {
            True => true,
            NotNegative(sum) => self.sums.get(&sum.terms).is_some_and(|c| *c <= sum.constant),
            All(facts) => facts.iter().all(|fact| self.has(fact)),
            Any(facts) => facts.iter().any(|fact| self.has(fact)),
            _ => false,
        }
    }

    /// Whether the sums alone cannot all be 0 or more.
    fn eliminate(&self, work: &mut usize) -> bool {
        let mut now = Known {
            sums: self.sums.clone(),
            ..Known::default()
        };
        loop {
            if now.contradiction {
                return true;
            }
            // The unknown that leaves the fewest sums goes first.
            let mut signs: HashMap<Unknown, (usize, usize)> = HashMap::default();
            for terms in now.sums.keys() {
                for (x, n) in terms {
                    let count = signs.entry(*x).or_default();
                    if *n > 0 { count.0 += 1 } else { count.1 += 1 }
                }
            }
            let Some((x, _)) = signs
                .into_iter()
                .min_by_key(|(x, (up, down))| ((up * down) as i64 - (up + down) as i64, *x))
            else {
                return false;
            };
            let (up, down): (Vec<Sum>, Vec<Sum>) = now.take(x).into_iter().partition(|sum| sum.count(x) > 0);
            for a in &up {
                for b in &down {
                    if *work == 0 || now.sums.len() > CROWD {
                        return now.contradiction;
                    }
                    *work -= 1;
                    let (n, m) = (a.count(x), -b.count(x));
                    let by = divisor(n, m);
                    // m * a + n * b, which has no x.
                    if let Some(sum) = a.times(m / by).and_then(|a| a.plus(n / by, b)) {
                        now.not_negative(sum);
                    }
                }
            }
        }
    }
}

/// The greatest common divisor, not negative.
fn divisor(a: i128, b: i128) -> i128 {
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
            self.unknowns.follows(&self.facts, goal)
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
            match (unknowns.follows(&known, &goal), so) {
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
