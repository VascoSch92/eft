//! Where an environment may run, whatever a resolver answers, when a check
//! can be trusted, and how a run ended.

use kernel::{
    Capabilities, Exclusion, Grade, Offer, RunBudget, admit, cut_short, run_end, trusted, unmet,
};
use types::{EndReason, RunEnd};

const REAL: Capabilities = Capabilities {
    runs_programs: true,
    network_allowlist: true,
    resource_limits: true,
};

fn names(names: &[&str]) -> Vec<String> {
    names.iter().map(|name| name.to_string()).collect()
}

/// `requires` on the runtime `pick`, with one runtime that has Python and
/// one that has `scripted`, and with one host allowed.
fn on(can: Capabilities, requires: &[&str], pick: &str) -> Result<Vec<String>, String> {
    let runtimes = [
        ("oci:py".to_string(), names(&["python-3.13", "pytest-8"])),
        ("fixture:a".to_string(), names(&["scripted", "python-3.13"])),
    ];
    let hosts = names(&["pypi.org"]);
    let offer = Offer {
        can,
        runtimes: &runtimes,
        hosts: &hosts,
    };
    admit(&names(requires), &offer, pick)
}

#[test]
fn a_run_reaches_the_hosts_that_it_asked_for_and_no_other() {
    assert_eq!(on(REAL, &["python-3.13"], "oci:py"), Ok(vec![]));
    assert_eq!(
        on(REAL, &["python-3.13", "host:pypi.org"], "oci:py"),
        Ok(names(&["pypi.org"]))
    );
}

#[test]
fn a_pick_is_refused_with_the_requirement_that_it_does_not_meet() {
    let no_list = Capabilities {
        network_allowlist: false,
        ..REAL
    };
    let no_limits = Capabilities {
        resource_limits: false,
        ..REAL
    };
    for (can, requires, pick, why) in [
        (REAL, &["python-3.13"][..], "oci:other", "oci:other"),
        (REAL, &["python-3.13", "node-24"], "oci:py", "node-24"),
        (REAL, &["host:example.org"], "oci:py", "example.org"),
        (no_list, &["host:pypi.org"], "oci:py", "list of hosts"),
        (no_limits, &["python-3.13"], "oci:py", "limits"),
    ] {
        let refused = on(can, requires, pick).unwrap_err();
        assert!(refused.contains(why), "{requires:?} on {pick}: {refused}");
    }
}

/// Even where the recipe says that the runtime has Python.
#[test]
fn a_provider_that_runs_no_programs_takes_a_scripted_environment_and_no_other() {
    let fixture = Capabilities {
        runs_programs: false,
        ..REAL
    };
    assert_eq!(on(fixture, &["scripted"], "fixture:a"), Ok(vec![]));
    for requires in [&["python-3.13"][..], &["scripted", "python-3.13"], &[]] {
        assert!(on(fixture, requires, "fixture:a").is_err(), "{requires:?}");
    }
    assert!(on(REAL, &["scripted"], "fixture:a").is_err());
}

#[test]
fn a_task_fits_an_environment_that_requires_all_that_it_needs() {
    let requires = names(&["python-3.13", "pytest-8"]);
    assert_eq!(unmet(&names(&["pytest-8"]), &requires), None);
    let needs = names(&["pytest-8", "node-24"]);
    assert_eq!(unmet(&needs, &requires), Some(&"node-24".to_string()));
}

#[test]
fn a_turn_that_failed_is_a_result_unless_its_time_was_up() {
    use EndReason::*;
    for (reason, late, end) in [
        (Completed, false, RunEnd::Finished),
        (Completed, true, RunEnd::Finished),
        (Failed, false, RunEnd::Finished),
        (Failed, true, RunEnd::Limit),
        (BudgetExhausted, false, RunEnd::Limit),
        (StoppedByYou, true, RunEnd::Limit),
    ] {
        assert_eq!(run_end(reason, late), end, "{reason:?}, late: {late}");
    }
}

/// A grade of these checks, by whether `new` and `old` pass.
fn grade(new: bool, old: bool) -> Grade {
    Grade {
        passed: new && old,
        checks: vec![("new".into(), new), ("old".into(), old)],
    }
}

#[test]
fn a_check_is_trusted_if_it_tells_a_fix_from_all_else_each_time() {
    let twice = |g: Grade| vec![g.clone(), g];
    let (start, fixed) = (twice(grade(false, true)), twice(grade(true, true)));
    let wrong = |g: Grade| vec![("w".to_string(), twice(g))];
    assert_eq!(trusted(&start, &fixed, &[]), Ok(()));
    for bad in [grade(false, true), grade(true, false), grade(false, false)] {
        assert_eq!(trusted(&start, &fixed, &wrong(bad)), Ok(()));
    }

    let flaky = |of: &str| Err(Exclusion::Flaky(of.into()));
    let differ = vec![grade(true, true), grade(true, true), grade(false, true)];
    assert_eq!(trusted(&differ, &fixed, &[]), flaky("the initial files"));
    assert_eq!(trusted(&start, &differ, &[]), flaky("the known fix"));
    let one = [("w".to_string(), differ)];
    assert_eq!(trusted(&start, &fixed, &one), flaky("`w`"));
    // Two that fail are not the same if other checks do.
    let other = vec![grade(false, true), grade(false, false)];
    assert_eq!(trusted(&other, &fixed, &[]), flaky("the initial files"));
    // One grade, or none, shows nothing.
    assert_eq!(
        trusted(&start[..1], &fixed, &[]),
        flaky("the initial files")
    );
    assert_eq!(trusted(&start, &[], &[]), flaky("the known fix"));

    assert_eq!(trusted(&fixed, &fixed, &[]), Err(Exclusion::StartPasses));
    let fails = |name: &str| Err(Exclusion::FixFails(vec![name.into()]));
    assert_eq!(trusted(&start, &start, &[]), fails("new"));
    // What worked must still work, also for a grader that lets it pass.
    let lax = Grade {
        passed: true,
        ..grade(true, false)
    };
    assert_eq!(trusted(&start, &twice(lax), &[]), fails("old"));
    // And a grader that says no needs no reason.
    let strict = Grade {
        passed: false,
        ..grade(true, true)
    };
    let no = trusted(&start, &twice(strict), &[]);
    assert_eq!(no, Err(Exclusion::FixFails(vec![])));
    let nothing_works = twice(grade(false, false));
    let kept = trusted(&nothing_works, &fixed, &[]);
    assert_eq!(kept, Err(Exclusion::NothingKept));
    // So does one that names what works only at the start.
    let renamed = twice(Grade {
        passed: true,
        checks: vec![("new".into(), true)],
    });
    let kept = trusted(&start, &renamed, &[]);
    assert_eq!(kept, Err(Exclusion::NothingKept));
    let passes = trusted(&start, &fixed, &wrong(grade(true, true)));
    assert_eq!(passes, Err(Exclusion::WrongPasses("w".into())));
}

/// A run is paid for before it starts, and tokens that are over buy none.
#[test]
fn a_spent_budget_starts_no_run() {
    let left = |runs, tokens| RunBudget { runs, tokens };
    assert_eq!(left(2, 100).start(), Some(left(1, 100)));
    assert_eq!(left(1, 100).after(40), left(1, 60));
    assert_eq!(left(1, 100).after(140), left(1, 0));
    for spent in [left(0, 100), left(2, 0), left(0, 0)] {
        assert_eq!(spent.start(), None, "{spent:?}");
    }
}

#[test]
fn only_a_run_that_the_budget_stopped_was_cut_short() {
    use RunEnd::*;
    for (end, used, left, own, is) in [
        (Limit, 100, 100, 500, CutShort),
        (Limit, 120, 100, 500, CutShort),
        // Its time was up, or its calls.
        (Limit, 90, 100, 500, Limit),
        // Its own limit was the lower one, or the same.
        (Limit, 120, 100, 80, Limit),
        (Limit, 100, 100, 100, Limit),
        // It was done by then.
        (Finished, 120, 100, 500, Finished),
        (SetupFailed, 0, 0, 500, SetupFailed),
    ] {
        let said = cut_short(end, used, left, own);
        assert_eq!(said, is, "{end:?} after {used} of {left}, own {own}");
    }
}
