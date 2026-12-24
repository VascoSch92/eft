//! T1: what a candidate may change of the plugins.

use kernel::{FrozenBy, Lists, Param, frozen, frozen_unknown, is_name, reviewed, tiers};
use proptest::prelude::*;
use types::{PluginKind, Tier};

fn param(text: &str) -> Param {
    Param::parse(text).unwrap_or_else(|| panic!("`{text}` is a name"))
}

#[test]
fn a_name_is_a_kind_and_a_plugin_or_every_plugin() {
    let every = param("policy.*");
    assert_eq!((every.kind, &every.name), (PluginKind::Policy, &None));
    let one = param("model-adapter.my_own-2");
    assert_eq!(one.kind, PluginKind::ModelAdapter);
    assert_eq!(one.name.as_deref(), Some("my_own-2"));
    for kind in PluginKind::ALL {
        assert_eq!(param(&format!("{}.*", kind.name())).kind, kind);
    }

    // A slot of eft.toml is no kind, and a tier is none.
    for none in [
        "",
        "policy",
        "policy.",
        ".mine",
        "policies.*",
        "kernel",
        "policy..mine",
        "policy.a/b",
        "policy.a\nb",
        "Policy.*",
        "*.mine",
        "*",
    ] {
        assert_eq!(Param::parse(none), None, "{none}");
    }

    // Whatever eft.toml can bind has a name here.
    for name in ["MyTool", "my.tool", "My tool", "**", "ünï"] {
        assert!(is_name(name));
        assert_eq!(param(&format!("tool.{name}")).name.as_deref(), Some(name));
    }

    assert!(every.names(PluginKind::Policy, "any"));
    assert!(!every.names(PluginKind::Tool, "any"));
    let one = param("tool.mine");
    assert!(one.names(PluginKind::Tool, "mine"));
    assert!(!one.names(PluginKind::Tool, "mine2"));
    assert!(!one.names(PluginKind::Policy, "mine"));
}

#[test]
fn the_recipe_freezes_what_it_names_and_what_it_does_not_train() {
    use PluginKind::{Policy, Tool};
    let none = Lists::default();
    // Without lists, the tier alone decides.
    assert_eq!(
        frozen(Tier::Kernel, Policy, "base", none),
        Some(FrozenBy::Tier)
    );
    assert_eq!(frozen(Tier::Free, Policy, "mine", none), None);
    assert_eq!(frozen(Tier::Gated, Tool, "mine", none), None);

    let (tools, mine) = ([param("tool.*")], [param("tool.mine")]);
    let lists = Lists {
        trainable: Some(&tools),
        frozen: &mine,
    };
    assert_eq!(
        frozen(Tier::Free, Tool, "mine", lists),
        Some(FrozenBy::Frozen)
    );
    assert_eq!(frozen(Tier::Free, Tool, "other", lists), None);
    assert_eq!(
        frozen(Tier::Free, Policy, "mine", lists),
        Some(FrozenBy::Trainable)
    );
    // A list that is there and names nothing trains nothing.
    let nothing = Lists {
        trainable: Some(&[]),
        frozen: &[],
    };
    assert_eq!(
        frozen(Tier::Free, Tool, "mine", nothing),
        Some(FrozenBy::Trainable)
    );
    // `frozen` alone leaves the rest to the tier.
    let only = Lists {
        trainable: None,
        frozen: &mine,
    };
    assert_eq!(
        frozen(Tier::Free, Tool, "mine", only),
        Some(FrozenBy::Frozen)
    );
    assert_eq!(frozen(Tier::Free, Policy, "mine", only), None);
}

#[test]
fn a_plugin_of_no_known_kind_is_frozen_if_it_may_be() {
    let by = |trainable: Option<&[Param]>, frozen: &[Param]| {
        frozen_unknown("mine", Lists { trainable, frozen })
    };
    assert_eq!(by(None, &[]), None);
    for frozen in ["policy.mine", "tool.mine", "tool.*"] {
        assert_eq!(by(None, &[param(frozen)]), Some(FrozenBy::Frozen));
    }
    assert_eq!(by(None, &[param("tool.other")]), None);
    // `tool.*` does not say that this is a tool.
    let trained = |name| by(Some(&[param(name)]), &[]);
    assert_eq!(trained("tool.*"), Some(FrozenBy::Trainable));
    assert_eq!(trained("tool.mine"), None);
}

#[test]
fn each_kind_has_its_tiers_and_only_a_policy_is_the_kernels() {
    for kind in PluginKind::ALL {
        let tiers = tiers(kind);
        assert!(!tiers.is_empty());
        assert_eq!(tiers.contains(&Tier::Kernel), kind == PluginKind::Policy);
        // The strictest is first: what says no tier is taken for it.
        let rank = |tier: &Tier| {
            [Tier::Kernel, Tier::Gated, Tier::Free]
                .iter()
                .position(|t| t == tier)
        };
        assert!(tiers.is_sorted_by_key(rank));
    }
}

fn tier() -> impl Strategy<Value = Tier> {
    prop_oneof![Just(Tier::Kernel), Just(Tier::Gated), Just(Tier::Free)]
}

fn kind() -> impl Strategy<Value = PluginKind> {
    proptest::sample::select(PluginKind::ALL.to_vec())
}

fn params() -> impl Strategy<Value = Vec<Param>> {
    let name = proptest::option::of(proptest::sample::select(vec!["a", "b", "c"]));
    let param = (kind(), name).prop_map(|(kind, name)| Param {
        kind,
        name: name.map(Into::into),
    });
    proptest::collection::vec(param, 0..4)
}

proptest! {
    /// T1: no list makes the kernel tier a candidate's to change, and a
    /// list only ever freezes more.
    #[test]
    fn no_list_trains_the_kernel_tier_and_frozen_wins(
        tier in tier(),
        kind in kind(),
        name in proptest::sample::select(vec!["a", "b", "c"]),
        trainable in proptest::option::of(params()),
        listed in params(),
    ) {
        let lists = Lists { trainable: trainable.as_deref(), frozen: &listed };
        let by = frozen(tier, kind, name, lists);
        if tier == Tier::Kernel {
            prop_assert_eq!(by, Some(FrozenBy::Tier));
        }
        if listed.iter().any(|param| param.names(kind, name)) {
            prop_assert!(by.is_some());
        }
        // What the lists leave to a candidate, the tier alone does too.
        if by.is_none() {
            prop_assert_eq!(frozen(tier, kind, name, Lists::default()), None);
        }
        // More in `frozen`, or less in `trainable`, never frees a plugin.
        let more = [listed.clone(), vec![Param { kind, name: None }]].concat();
        let stricter = Lists { trainable: trainable.as_deref(), frozen: &more };
        prop_assert!(frozen(tier, kind, name, stricter).is_some());
        if by.is_some() {
            let fewer = Lists { trainable: Some(&[]), frozen: &listed };
            prop_assert!(frozen(tier, kind, name, fewer).is_some());
        }
    }
}

#[test]
fn a_change_to_a_gated_plugin_needs_your_review_whatever_the_candidate_says() {
    use PluginKind::*;
    let (gated, free) = (Some(Tier::Gated), Some(Tier::Free));
    for (kind, main, now, needs) in [
        // Its tier on `main` counts.
        (Projection, gated, free, true),
        (Projection, free, free, false),
        // It may ask for a review, and a new one has no way out of it.
        (Projection, free, gated, true),
        (Projection, None, free, true),
        (Messages, gated, None, true),
        (ModelAdapter, None, gated, true),
        // A kind that is never gated needs none.
        (Tool, None, free, false),
        (Tool, free, free, false),
        (Policy, None, free, false),
    ] {
        assert_eq!(
            reviewed(kind, main, now),
            needs,
            "{kind:?} {main:?} {now:?}"
        );
    }
}
