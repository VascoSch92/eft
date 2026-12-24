//! Default resolver: picks the first runtime of the offer that has all that
//! an environment requires. The offer is in the order of the names of the
//! runtimes. The host checks the pick.

// The generated glue passes a flattened environment and offer.
#![allow(clippy::too_many_arguments)]

wit_bindgen::generate!({ path: "../../wit", world: "harness:api/resolver" });

use serde_json::Value;

struct ResolveFirst;

impl Guest for ResolveFirst {
    fn resolve(environment: Artifact, offer: ProviderOffer) -> Result<PlanDraft, String> {
        let body: Value = serde_json::from_str(&environment.body)
            .map_err(|e| format!("the environment is not JSON: {e}"))?;
        let requires: Vec<&str> = body["requires"]
            .as_array()
            .ok_or("the environment has no list `requires`")?
            .iter()
            .filter_map(Value::as_str)
            .collect();
        let runtimes: Vec<(&str, &[String])> = offer
            .runtimes
            .iter()
            .map(|r| (r.runtime.as_str(), &r.provides[..]))
            .collect();
        let runtime = first(&requires, &runtimes)?.into();
        Ok(PlanDraft { runtime })
    }
}

export!(ResolveFirst);

/// The first runtime that has all of `requires` but the hosts, which are no
/// runtime's to have.
fn first<'a>(requires: &[&str], runtimes: &[(&'a str, &[String])]) -> Result<&'a str, String> {
    let lacks = |provides: &[String]| {
        let mut names = requires.iter().filter(|name| !name.starts_with("host:"));
        names
            .find(|name| !provides.iter().any(|has| has == *name))
            .copied()
    };
    let mut why = "the offer has no runtime".to_string();
    for (runtime, provides) in runtimes {
        match lacks(provides) {
            None => return Ok(runtime),
            Some(name) => why = format!("no runtime has all: `{runtime}` has no `{name}`"),
        }
    }
    Err(why)
}

#[cfg(test)]
mod tests {
    use super::first;

    #[test]
    fn it_picks_the_first_that_has_all_or_says_what_is_missing() {
        let has = |names: &[&str]| -> Vec<String> { names.iter().map(|n| n.to_string()).collect() };
        let (a, b) = (has(&["python-3.13"]), has(&["python-3.13", "pytest-8"]));
        let offer = [("a", &a[..]), ("b", &b[..]), ("c", &b[..])];
        assert_eq!(first(&["python-3.13"], &offer), Ok("a"));
        assert_eq!(first(&["pytest-8", "host:pypi.org"], &offer), Ok("b"));
        let e = first(&["node-24"], &offer).unwrap_err();
        assert!(e.contains("`node-24`"), "{e}");
        assert!(first(&[], &[]).is_err());
    }
}
