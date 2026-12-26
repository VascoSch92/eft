//! The comparison of a candidate with `main` in fresh runs (docs/11,
//! 11.13): which run is next, when a run is tried again, and what all of
//! them say together. Nothing here runs anything.
//!
//! A comparison that is not complete says nothing of the candidate: it
//! names no family that the candidate fixed or broke, and your rule does
//! not hold of it. So whoever stops a run, or lets it fail, gains nothing.

use std::num::NonZeroU32;

use types::RunEnd;

use crate::{Failure, Measured, Rule, broken};

/// How often a run is set up, if the workspace can't be. The agent did
/// nothing by then, so another try is no second chance.
const SETUPS: u32 = 3;

/// The two versions that are compared.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Side {
    Main,
    Candidate,
}

/// One run of a comparison.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Paired {
    /// Its case, counted through all families.
    pub case: usize,
    pub repeat: u32,
    pub side: Side,
}

/// What a run showed of its version.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Shown {
    pub passed: bool,
    /// In and out.
    pub tokens: u64,
}

/// Why a run showed nothing of its version. It is no failed task.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Missing {
    /// It did not run yet.
    NotRun,
    /// Its workspace could not be set up. The agent did nothing.
    Setup,
    /// The model's provider gave no reply that could be used.
    Outage,
    /// What checks the task gave no answer.
    Ungraded,
    /// The tokens of the decision were spent.
    Tokens,
}

/// Whether a model call that gave no reply failed for the provider's sake: so
/// it is, unless the status says that what it was sent is to blame. A version
/// can cause that one, and it is its own failure.
pub fn outage(failure: &Failure) -> bool {
    !matches!(failure.status, Some(400 | 404 | 413 | 422))
}

/// What a run showed that ended with `end` and took `tokens`: `outage` is
/// whether the provider gave no reply to its last call, and `passed` is its grade.
pub fn shown(
    end: RunEnd,
    outage: bool,
    passed: Option<bool>,
    tokens: u64,
) -> Result<Shown, Missing> {
    match end {
        RunEnd::SetupFailed => Err(Missing::Setup),
        RunEnd::CutShort => Err(Missing::Tokens),
        // Whatever it left, the agent was not done with it.
        _ if outage => Err(Missing::Outage),
        RunEnd::Ungraded => Err(Missing::Ungraded),
        RunEnd::Finished | RunEnd::Limit => match passed {
            Some(passed) => Ok(Shown { passed, tokens }),
            None => Err(Missing::Ungraded),
        },
    }
}

/// What one decision may spend.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RunLimits {
    pub runs: u64,
    /// In and out, of both versions.
    pub tokens: u64,
}

/// The cases of one family.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FamilyCases {
    /// How many are run.
    pub fresh: usize,
    /// What the replay of its conversation gave each time, if you ask for
    /// that too: one more case. Else it is empty.
    pub replayed: Vec<Measured>,
}

/// Why a comparison does not begin.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unfit {
    /// It has no case, and would show nothing.
    NoCase,
    /// A replay was not measured as often as each case is run.
    Replayed,
    /// It takes more runs than one decision may.
    TooMany { runs: u64, max: u64 },
}

/// The runs of one decision. It says which is next, and takes what that one
/// showed: no other can be added, left out or put in its place.
#[derive(Clone, Debug)]
pub struct Comparison {
    families: Vec<FamilyCases>,
    /// All cases that are run.
    cases: usize,
    repeats: u32,
    max_tokens: u64,
    /// What each run showed, in their order.
    shown: Vec<Shown>,
    /// How often the next one could not be set up.
    setups: u32,
    /// Why it ended with a run that showed nothing.
    ended: Option<Missing>,
}

/// What a comparison says.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Compared {
    Complete {
        /// The families that the candidate fixed, by their places.
        fixed: Vec<usize>,
        broken: Vec<usize>,
        /// The tokens of `main` and of the candidate.
        tokens: [u64; 2],
    },
    Incomplete(Missing),
}

impl Comparison {
    /// Of `families`, each case `repeats` times with each version. The runs
    /// are counted here, before the first.
    pub fn new(
        families: Vec<FamilyCases>,
        repeats: NonZeroU32,
        limits: RunLimits,
    ) -> Result<Comparison, Unfit> {
        let repeats = repeats.get();
        let mut replays = families.iter().map(|f| f.replayed.len());
        if !replays.all(|n| n == 0 || n == repeats as usize) {
            return Err(Unfit::Replayed);
        }
        if families.iter().all(|f| *f == FamilyCases::default()) {
            return Err(Unfit::NoCase);
        }
        let cases: usize = families.iter().map(|f| f.fresh).sum();
        let runs = (cases as u64).saturating_mul(2 * u64::from(repeats));
        if runs > limits.runs {
            let max = limits.runs;
            return Err(Unfit::TooMany { runs, max });
        }
        Ok(Comparison {
            families,
            cases,
            repeats,
            max_tokens: limits.tokens,
            shown: Vec::new(),
            setups: 0,
            ended: None,
        })
    }

    /// The next run, and the tokens that it may take. `None` if there is
    /// none: all ran, one showed nothing, or the tokens are spent.
    ///
    /// All cases run once before one runs again, so that a provider that
    /// changes does so for all. `main` goes first for every other case, and
    /// the next time for the others.
    pub fn next(&self) -> Option<(Paired, u64)> {
        let n = self.shown.len();
        let left = self.max_tokens.saturating_sub(self.tokens());
        let runs = self.cases * self.repeats as usize * 2;
        if n == runs || self.ended.is_some() || left == 0 {
            return None;
        }
        let (pair, second) = (n / 2, n % 2 == 1);
        let (case, repeat) = (pair % self.cases, pair / self.cases);
        let main_first = (case + repeat).is_multiple_of(2);
        let side = match main_first != second {
            true => Side::Main,
            false => Side::Candidate,
        };
        let repeat = repeat as u32;
        Some((Paired { case, repeat, side }, left))
    }

    /// The tokens of all runs so far.
    fn tokens(&self) -> u64 {
        let tokens = self.shown.iter().map(|shown| shown.tokens);
        tokens.fold(0, u64::saturating_add)
    }

    /// Takes what the [`next`](Self::next) run showed. One that could not be
    /// set up is next again, a few times. Any other that showed nothing ends
    /// the comparison. Without a next one this does nothing.
    pub fn ran(&mut self, showed: Result<Shown, Missing>) {
        if self.next().is_none() {
            return;
        }
        match showed {
            Ok(shown) => {
                self.shown.push(shown);
                self.setups = 0;
            }
            Err(Missing::Setup) if self.setups + 1 < SETUPS => self.setups += 1,
            Err(why) => self.ended = Some(why),
        }
    }

    /// What it says now.
    pub fn compared(&self) -> Compared {
        if let Some(why) = self.ended {
            return Compared::Incomplete(why);
        }
        if self.shown.len() < self.cases * self.repeats as usize * 2 {
            return Compared::Incomplete(match self.tokens() >= self.max_tokens {
                true => Missing::Tokens,
                false => Missing::NotRun,
            });
        }
        let of = |case: usize, repeat: usize| {
            let pair = 2 * (repeat * self.cases + case);
            let (first, second) = (self.shown[pair], self.shown[pair + 1]);
            match (case + repeat).is_multiple_of(2) {
                true => [first, second],
                false => [second, first],
            }
        };
        let (mut fixes, mut breaks) = (Vec::new(), Vec::new());
        let (mut tokens, mut from) = ([0u64; 2], 0);
        for (family, FamilyCases { fresh, replayed }) in self.families.iter().enumerate() {
            let mut cases = Vec::new();
            for case in from..from + fresh {
                let mut measured = Vec::new();
                for repeat in 0..self.repeats as usize {
                    let [before, after] = of(case, repeat);
                    tokens[0] = tokens[0].saturating_add(before.tokens);
                    tokens[1] = tokens[1].saturating_add(after.tokens);
                    measured.push(Measured {
                        before: before.passed,
                        after: after.passed,
                    });
                }
                cases.push(measured);
            }
            from += fresh;
            if !replayed.is_empty() {
                cases.push(replayed.clone());
            }
            if family_broken(&cases) {
                breaks.push(family);
            }
            if family_fixed(&cases) {
                fixes.push(family);
            }
        }
        Compared::Complete {
            fixed: fixes,
            broken: breaks,
            tokens,
        }
    }
}

/// Whether the candidate broke a family, by every measurement of each of
/// its cases: in one of them, a case passes with `main` and fails with the
/// candidate.
pub fn family_broken(cases: &[Vec<Measured>]) -> bool {
    cases.iter().any(|case| broken(case))
}

/// Whether the candidate fixed a family: each time all cases pass with the
/// candidate, so it broke none, and not all with `main`. With one case this is
/// [`fixed`](crate::fixed).
pub fn family_fixed(cases: &[Vec<Measured>]) -> bool {
    let Some(first) = cases.first().filter(|case| !case.is_empty()) else {
        return false;
    };
    let even = cases.iter().all(|case| case.len() == first.len());
    let each = |i: usize| cases.iter().map(move |case| case[i]);
    even && (0..first.len()).all(|i| each(i).all(|m| m.after) && !each(i).all(|m| m.before))
}

/// How many more tokens the candidate may take than `main`, in percent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CostCap(pub u32);

impl CostCap {
    pub fn holds(self, [main, candidate]: [u64; 2]) -> bool {
        let most = u128::from(main) * (100 + u128::from(self.0));
        u128::from(candidate) * 100 <= most
    }
}

impl Compared {
    /// Whether your rule holds of it, and your cap on the cost if there is
    /// one. Of one that is not complete it never does.
    pub fn holds(&self, rule: Rule, cost: Option<CostCap>) -> bool {
        match self {
            Compared::Incomplete(_) => false,
            Compared::Complete {
                fixed,
                broken,
                tokens,
            } => {
                rule.holds(fixed.len() as u32, broken.len() as u32)
                    && cost.is_none_or(|cap| cap.holds(*tokens))
            }
        }
    }
}
