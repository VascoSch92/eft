//! Where an environment may run, whatever a resolver answers, and how a run
//! ended.

use kernel::{Capabilities, Offer, admit, run_end, unmet};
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
