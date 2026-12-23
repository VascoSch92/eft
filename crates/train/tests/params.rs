//! `[params]` of the recipe: which plugins a candidate may change (T1).

use kernel::{FrozenBy, frozen};
use train::{Error, Params, Recipe};
use types::{PluginKind, Tier};

const RECIPE: &str = r#"
[objective]
outcomes = ["denied_not_allowed"]

[windows]
dev = 1
gate = 1
test = 1

[gate]
rule = "net_gain >= 3"
regressions = 1
reproduce = 2
cap = 1
queries = 1
"#;

fn with(params: &str) -> Result<Recipe, Error> {
    Recipe::parse(&format!("{RECIPE}\n{params}"))
}

#[test]
fn a_recipe_without_params_leaves_what_is_trained_to_the_tiers() {
    let none = with("").unwrap().params;
    assert_eq!(none, Params::default());
    assert_eq!((&none.trainable, none.frozen.len()), (&None, 0));
    let lists = none.lists();
    assert_eq!(frozen(Tier::Free, PluginKind::Tool, "mine", lists), None);
    assert_eq!(
        frozen(Tier::Gated, PluginKind::Messages, "mine", lists),
        None
    );
    let by = frozen(Tier::Kernel, PluginKind::Policy, "base", lists);
    assert_eq!(by, Some(FrozenBy::Tier));
    // The table alone says as much.
    assert_eq!(with("[params]\n").unwrap().params, none);
}

#[test]
fn params_name_the_plugins_that_a_candidate_changes_and_those_it_does_not() {
    let params =
        "[params]\ntrainable = [\"policy.*\", \"tool.mine\"]\nfrozen = [\"policy.strict\"]\n";
    let params = with(params).unwrap().params;
    let lists = params.lists();
    let by = |tier, kind, name| frozen(tier, kind, name, lists);
    assert_eq!(by(Tier::Free, PluginKind::Policy, "new"), None);
    assert_eq!(by(Tier::Free, PluginKind::Tool, "mine"), None);
    let strict = by(Tier::Free, PluginKind::Policy, "strict");
    assert_eq!(strict, Some(FrozenBy::Frozen));
    let other = by(Tier::Free, PluginKind::Tool, "other");
    assert_eq!(other, Some(FrozenBy::Trainable));
    // T1: `policy.*` names the policy of the kernel tier, and trains it
    // no more for that.
    let base = by(Tier::Kernel, PluginKind::Policy, "base");
    assert_eq!(base, Some(FrozenBy::Tier));

    // `frozen` alone freezes what it names, and no more.
    let params = with("[params]\nfrozen = [\"tool.*\"]\n").unwrap().params;
    let lists = params.lists();
    let tool = frozen(Tier::Free, PluginKind::Tool, "mine", lists);
    assert_eq!(tool, Some(FrozenBy::Frozen));
    assert_eq!(frozen(Tier::Free, PluginKind::Policy, "mine", lists), None);
    // A `trainable` that names nothing trains nothing.
    let params = with("[params]\ntrainable = []\n").unwrap().params;
    let tool = frozen(Tier::Free, PluginKind::Tool, "mine", params.lists());
    assert_eq!(tool, Some(FrozenBy::Trainable));
}

#[test]
fn a_name_that_eft_does_not_read_is_an_error() {
    let why = |params: &str| {
        let e = with(params).unwrap_err();
        assert!(matches!(e, Error::Recipe(_)), "{e}");
        e.to_string()
    };
    // The names of the sketch in docs/11 are parts of eft, not plugins,
    // and a slot of eft.toml is no kind.
    for name in [
        "kernel",
        "approval",
        "policies.*",
        "policy",
        "notes.*",
        "policy.",
        "policy.a/b",
        "",
    ] {
        for list in ["trainable", "frozen"] {
            let e = why(&format!("[params]\n{list} = [\"{name}\"]\n"));
            assert!(e.contains(&format!("`{name}` names no plugin")), "{e}");
            assert!(e.contains("messages, projection, policy, tool, model-adapter"));
        }
    }
    let e = why("[params]\ntrainable = [\"policy.*\"]\nfreeze = []\n");
    assert!(e.contains("unknown field `freeze`"), "{e}");
    let e = why("[params]\ntrainable = \"policy.*\"\n");
    assert!(e.contains("trainable"), "{e}");
    let e = why("[params]\nfrozen = [1]\n");
    assert!(e.contains("frozen"), "{e}");
}

#[test]
fn validators_are_named_by_where_they_are_in_the_source() {
    assert!(with("").unwrap().validators.extra.is_empty());
    let two = "[validators]\nextra = [\"./validators/no-keys\", \"./validators/b\"]\n";
    assert_eq!(with(two).unwrap().validators.extra, ["no-keys", "b"]);
    for wrong in [
        "no-keys",
        "./no-keys",
        "./validators/",
        "./validators/../plugins/mine",
        "check://ci.local/harness",
    ] {
        let e = with(&format!("[validators]\nextra = [\"{wrong}\"]\n")).unwrap_err();
        assert!(e.to_string().contains("names no validator"), "{wrong}: {e}");
    }
}
