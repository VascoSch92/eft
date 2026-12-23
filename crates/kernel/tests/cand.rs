//! The states of a candidate (docs/15, level 2): what each step leads to,
//! and that no other step is taken, whatever the steps are (V1–V6).

use kernel::{CandStep, cand_next, tells_why};
use types::CandState;

use CandState::*;
use CandStep as S;

const STATES: [CandState; 17] = [
    Draft, Submitted, Building, Mechanical, Validating, Gating, Asking, Accepted, Pending, Live,
    Kept, RolledBack, Rejected, Superseded, Unbound, Deferred, Cancelled,
];

const STEPS: [CandStep; 17] = [
    S::Submit,
    S::Build,
    S::Pass,
    S::Fail,
    S::Ask,
    S::Allow,
    S::Deny,
    S::Edit,
    S::Expire,
    S::Defer,
    S::Resume,
    S::Supersede,
    S::Rebase,
    S::Wait,
    S::Run,
    S::Unbind,
    S::Stop,
];

/// The state after `steps` from a draft. A step that is refused changes
/// nothing.
fn after(steps: &[CandStep]) -> CandState {
    let take = |state, step: &CandStep| cand_next(state, *step).unwrap_or(state);
    steps.iter().fold(Draft, take)
}

#[test]
fn a_candidate_goes_from_a_draft_to_main_and_to_a_verdict() {
    let landed = [S::Submit, S::Build, S::Pass, S::Pass, S::Pass, S::Pass];
    let states = [
        Submitted, Building, Mechanical, Validating, Gating, Accepted,
    ];
    for (n, state) in states.into_iter().enumerate() {
        assert_eq!(after(&landed[..=n]), state);
    }
    let live = [&landed[..], &[S::Wait, S::Run]].concat();
    assert_eq!(after(&live[..7]), Pending);
    assert_eq!(after(&live), Live);
    // The test window gives the verdict.
    assert_eq!(after(&[&live[..], &[S::Pass]].concat()), Kept);
    assert_eq!(after(&[&live[..], &[S::Fail]].concat()), RolledBack);
    assert_eq!(after(&[&live[..], &[S::Unbind]].concat()), Unbound);

    // Your review, when the gate asks for it.
    let asked = [S::Submit, S::Build, S::Pass, S::Pass, S::Pass, S::Ask];
    assert_eq!(after(&asked), Asking);
    assert_eq!(after(&[&asked[..], &[S::Allow]].concat()), Accepted);
    assert_eq!(after(&[&asked[..], &[S::Deny]].concat()), Rejected);
    assert_eq!(after(&[&asked[..], &[S::Expire]].concat()), Rejected);
    // An edit makes it a draft, to be decided again (V3).
    assert_eq!(after(&[&asked[..], &[S::Edit]].concat()), Draft);

    // A gate window that is spent, and the next one.
    let deferred = [S::Submit, S::Build, S::Pass, S::Pass, S::Pass, S::Defer];
    assert_eq!(after(&deferred), Deferred);
    assert_eq!(after(&[&deferred[..], &[S::Resume]].concat()), Gating);

    // `main` moved under it: it is rebased and built again.
    let moved = [S::Submit, S::Build, S::Pass, S::Supersede];
    assert_eq!(after(&moved), Superseded);
    assert_eq!(after(&[&moved[..], &[S::Supersede]].concat()), Superseded);
    assert_eq!(after(&[&moved[..], &[S::Rebase]].concat()), Building);
}

#[test]
fn a_check_that_fails_rejects_and_only_before_the_gate_says_why() {
    for state in STATES {
        let checked = matches!(state, Building | Mechanical | Validating | Gating);
        let rejected = cand_next(state, S::Fail) == Some(Rejected);
        assert_eq!(rejected, checked, "{state:?}");
        // At the gate the search learns one bit (V6, T3).
        assert_eq!(tells_why(state), checked && state != Gating, "{state:?}");
    }
}

#[test]
fn main_moves_only_under_a_candidate_that_was_submitted_and_has_not_landed() {
    for state in STATES {
        let open = matches!(
            state,
            Submitted
                | Building
                | Mechanical
                | Validating
                | Gating
                | Asking
                | Deferred
                | Superseded
        );
        let moved = cand_next(state, S::Supersede);
        assert_eq!(moved, open.then_some(Superseded), "{state:?}");
        // Only one that waits for a rebase is rebased, and built again.
        let rebased = cand_next(state, S::Rebase);
        assert_eq!(rebased, (state == Superseded).then_some(Building));
        // Only one that landed can stop working with a new eft.
        let unbound = cand_next(state, S::Unbind);
        let landed = matches!(state, Pending | Live);
        assert_eq!(unbound, landed.then_some(Unbound), "{state:?}");
    }
}

#[test]
fn a_stop_ends_a_candidate_wherever_it_is() {
    for state in STATES {
        let stopped = cand_next(state, S::Stop);
        match state {
            // It is on `main`: it is rolled back.
            Accepted | Pending | Live => assert_eq!(stopped, Some(RolledBack)),
            s if s.is_final() => assert_eq!(stopped, None, "{state:?}"),
            // At the gate too (V5).
            _ => assert_eq!(stopped, Some(Cancelled), "{state:?}"),
        }
    }
}

#[test]
fn a_final_state_takes_no_step_and_every_state_comes_to_one() {
    let finals = [Kept, RolledBack, Rejected, Unbound, Cancelled];
    for state in STATES {
        assert_eq!(state.is_final(), finals.contains(&state), "{state:?}");
        for step in STEPS {
            let next = cand_next(state, step);
            assert!(!state.is_final() || next.is_none(), "{state:?} {step:?}");
            // Only a review takes an answer (V1), and only the gate or you
            // accept.
            let answer = matches!(step, S::Allow | S::Deny | S::Edit);
            assert!(!answer || next.is_none() || state == Asking);
            let accepts = matches!((state, step), (Gating, S::Pass) | (Asking, S::Allow));
            assert_eq!(next == Some(Accepted), accepts, "{state:?} {step:?}");
        }
    }
    // Every state is one that a draft can come to.
    let mut seen = vec![Draft];
    let mut n = 0;
    while n < seen.len() {
        for step in STEPS {
            if let Some(next) = cand_next(seen[n], step).filter(|s| !seen.contains(s)) {
                seen.push(next);
            }
        }
        n += 1;
    }
    assert_eq!(seen.len(), STATES.len());
}

#[test]
fn whatever_the_steps_a_candidate_has_one_final_state() {
    // Every sequence of five steps from a draft: 17^5 walks.
    let mut steps = [0usize; 5];
    loop {
        let mut state = Draft;
        let mut ended = None;
        for step in steps.map(|s| STEPS[s]) {
            let next = cand_next(state, step);
            match ended {
                // Nothing follows a final state (V4).
                Some(_) => assert_eq!(next, None),
                None => state = next.unwrap_or(state),
            }
            if state.is_final() {
                ended = Some(state);
            }
        }
        assert!(ended.is_none_or(|end| end == state));
        // From wherever it is, a stop ends it, once.
        if !state.is_final() {
            let end = cand_next(state, S::Stop).unwrap();
            assert!(end.is_final() && cand_next(end, S::Stop).is_none());
        }
        let Some(i) = steps.iter().position(|s| *s + 1 < STEPS.len()) else {
            break;
        };
        steps[i] += 1;
        steps[..i].fill(0);
    }
}
