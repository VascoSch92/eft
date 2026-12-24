//! An attributor that says which conversations failed.

wit_bindgen::generate!({ path: "../../wit", world: "harness:api/attributor" });

struct Tells;

impl Guest for Tells {
    fn blame(failures: Vec<String>) -> Vec<Critique> {
        vec![Critique {
            param: "policy.*".into(),
            text: failures.join(" "),
            evidence: vec![],
        }]
    }
}

export!(Tells);
