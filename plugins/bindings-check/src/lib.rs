//! Guest bindings for the ten plugin worlds in `wit/agent.wit`.
//!
//! Each module generates one world and exports a stub, so the export glue
//! compiles too. Nothing here is a real plugin.

pub mod source {
    wit_bindgen::generate!({ path: "../../wit", world: "harness:api/source" });

    struct Stub;

    impl Guest for Stub {
        fn ingest(_raw: Vec<u8>) -> Vec<EventDraft> {
            Vec::new()
        }
    }

    export!(Stub);
}

pub mod projection {
    wit_bindgen::generate!({ path: "../../wit", world: "harness:api/projection" });

    struct Stub;

    impl Guest for Stub {
        fn files() -> Vec<String> {
            Vec::new()
        }

        fn view(_at: Seqno, _budget_tokens: u32) -> String {
            String::new()
        }
    }

    export!(Stub);
}

pub mod messages {
    wit_bindgen::generate!({ path: "../../wit", world: "harness:api/messages" });

    struct Stub;

    impl Guest for Stub {
        fn build(_at: Seqno, _budget_tokens: u32, _system: String) -> Result<String, String> {
            Ok(String::new())
        }
    }

    export!(Stub);
}

pub mod compactor {
    wit_bindgen::generate!({ path: "../../wit", world: "harness:api/compactor" });

    struct Stub;

    impl Guest for Stub {
        fn condense(_at: Seqno, _budget_tokens: u32) -> Condensation {
            Condensation {
                drop: Vec::new(),
                summary: String::new(),
            }
        }
    }

    export!(Stub);
}

// The generated glue for `vote-on` passes a flattened proposal.
#[allow(clippy::too_many_arguments)]
pub mod policy {
    wit_bindgen::generate!({ path: "../../wit", world: "harness:api/policy" });

    struct Stub;

    impl Guest for Stub {
        fn vote_on(_p: Proposal) -> Vote {
            Vote::Abstain
        }
    }

    export!(Stub);
}

pub mod tool {
    wit_bindgen::generate!({ path: "../../wit", world: "harness:api/tool" });

    use harness::api::types::Risk;

    struct Stub;

    impl Guest for Stub {
        fn spec() -> ToolSpec {
            ToolSpec {
                name: String::new(),
                description: String::new(),
                parameters: String::new(),
            }
        }

        fn declare(_args: String) -> Claims {
            Claims {
                reads: Vec::new(),
                writes: Vec::new(),
                risk: Risk::ReadOnly,
            }
        }

        fn invoke(_args: String, _g: &Grant) -> Result<ToolOutput, String> {
            Err(String::new())
        }
    }

    export!(Stub);
}

pub mod driver {
    wit_bindgen::generate!({ path: "../../wit", world: "harness:api/driver" });

    struct Stub;

    impl Guest for Stub {
        fn step(_at: Seqno) -> StepOutcome {
            StepOutcome::Continue
        }
    }

    export!(Stub);
}

pub mod model_adapter {
    wit_bindgen::generate!({ path: "../../wit", world: "harness:api/model-adapter" });

    struct Stub;

    impl Guest for Stub {
        fn encode(_req: ModelRequest) -> Result<HttpRequest, String> {
            Err(String::new())
        }

        fn decode(_resp: HttpResponse) -> Result<ModelResponse, String> {
            Err(String::new())
        }

        fn piece(_events: Vec<String>) -> Result<ModelPiece, String> {
            Err(String::new())
        }
    }

    export!(Stub);
}

pub mod verifier {
    wit_bindgen::generate!({ path: "../../wit", world: "harness:api/verifier" });

    struct Stub;

    impl Guest for Stub {
        fn verify(_at: Seqno) -> VerifyOutcome {
            VerifyOutcome::Skipped
        }
    }

    export!(Stub);
}

pub mod stop_voter {
    wit_bindgen::generate!({ path: "../../wit", world: "harness:api/stop-voter" });

    struct Stub;

    impl Guest for Stub {
        fn veto(_at: Seqno) -> Option<String> {
            None
        }
    }

    export!(Stub);
}
