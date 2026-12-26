//! Host bindings for the plugin worlds in `wit/agent.wit` that the host
//! loads. `plugins/bindings-check` compiles the guest side of every world.
//!
//! The `tool` world imports every shared interface, so its module generates
//! them once and the other worlds reuse them through `with`: one Rust type
//! per WIT type. The `grant` resource maps to the kernel's [`Grant`], so a
//! tool's `borrow<grant>` is a handle to a grant the kernel minted.

pub use kernel::Grant;

pub mod tool {
    wasmtime::component::bindgen!({
        path: "../../wit",
        world: "harness:api/tool",
        imports: { default: trappable },
        with: { "harness:api/types.grant": kernel::Grant },
    });
}

pub mod projection {
    wasmtime::component::bindgen!({
        path: "../../wit",
        world: "harness:api/projection",
        with: {
            "harness:api/types": super::tool::harness::api::types,
            "harness:api/log-read": super::tool::harness::api::log_read,
        },
    });
}

pub mod messages {
    wasmtime::component::bindgen!({
        path: "../../wit",
        world: "harness:api/messages",
        with: {
            "harness:api/types": super::tool::harness::api::types,
            "harness:api/log-read": super::tool::harness::api::log_read,
        },
    });
}

pub mod policy {
    wasmtime::component::bindgen!({
        path: "../../wit",
        world: "harness:api/policy",
        with: {
            "harness:api/types": super::tool::harness::api::types,
            "harness:api/log-read": super::tool::harness::api::log_read,
        },
    });
}

pub mod model_adapter {
    wasmtime::component::bindgen!({
        path: "../../wit",
        world: "harness:api/model-adapter",
        with: { "harness:api/wire-types": super::tool::harness::api::wire_types },
    });
}

pub mod validator {
    wasmtime::component::bindgen!({
        path: "../../wit",
        world: "harness:api/validator",
    });
}

pub mod search {
    wasmtime::component::bindgen!({
        path: "../../wit",
        world: "harness:api/search",
        imports: { default: trappable },
        with: { "harness:api/types": super::tool::harness::api::types },
    });
}

pub mod attributor {
    wasmtime::component::bindgen!({
        path: "../../wit",
        world: "harness:api/attributor",
        with: {
            "harness:api/types": super::tool::harness::api::types,
            "harness:api/train-data": super::search::harness::api::train_data,
            "harness:api/proposer-model": super::search::harness::api::proposer_model,
            "harness:api/train-types": super::search::harness::api::train_types,
        },
    });
}

pub mod resolver {
    wasmtime::component::bindgen!({
        path: "../../wit",
        world: "harness:api/resolver",
        additional_derives: [PartialEq],
        with: { "harness:api/types": super::tool::harness::api::types },
    });
}

pub mod generator {
    wasmtime::component::bindgen!({
        path: "../../wit",
        world: "harness:api/generator",
        imports: { default: trappable },
        with: {
            "harness:api/types": super::tool::harness::api::types,
            "harness:api/task-types": super::resolver::harness::api::task_types,
            "harness:api/proposer-model": super::search::harness::api::proposer_model,
        },
    });
}

pub mod transformer {
    wasmtime::component::bindgen!({
        path: "../../wit",
        world: "harness:api/transformer",
        with: {
            "harness:api/types": super::tool::harness::api::types,
            "harness:api/task-types": super::resolver::harness::api::task_types,
            "harness:api/artifact-read": super::generator::harness::api::artifact_read,
        },
    });
}

pub mod sampler {
    wasmtime::component::bindgen!({
        path: "../../wit",
        world: "harness:api/sampler",
        imports: { default: trappable },
        with: {
            "harness:api/types": super::tool::harness::api::types,
            "harness:api/train-data": super::search::harness::api::train_data,
            "harness:api/task-types": super::resolver::harness::api::task_types,
            "harness:api/artifact-read": super::generator::harness::api::artifact_read,
        },
    });
}

pub mod task_search {
    wasmtime::component::bindgen!({
        path: "../../wit",
        world: "harness:api/task-search",
        imports: { default: trappable },
        with: {
            "harness:api/types": super::tool::harness::api::types,
            "harness:api/train-data": super::search::harness::api::train_data,
            "harness:api/train-types": super::search::harness::api::train_types,
            "harness:api/ledger": super::search::harness::api::ledger,
            "harness:api/candidates": super::search::harness::api::candidates,
            "harness:api/proposer-model": super::search::harness::api::proposer_model,
            "harness:api/task-types": super::resolver::harness::api::task_types,
            "harness:api/artifact-read": super::generator::harness::api::artifact_read,
            "harness:api/artifact-index": super::sampler::harness::api::artifact_index,
        },
    });
}

pub mod task_verifier {
    wasmtime::component::bindgen!({
        path: "../../wit",
        world: "harness:api/task-verifier",
        with: {
            "harness:api/types": super::tool::harness::api::types,
            "harness:api/task-types": super::resolver::harness::api::task_types,
        },
    });
}

#[cfg(test)]
mod tests {
    use super::Grant;
    use super::tool::Tool;
    use wasmtime::Store;
    use wasmtime::component::Resource;

    /// Compiles only if a tool's `borrow<grant>` is a handle to the kernel's `Grant`.
    #[allow(dead_code)]
    fn tool_borrows_host_grant(tool: &Tool, store: &mut Store<()>, g: Resource<Grant>) {
        let _ = tool.call_invoke(store, "{}", g);
    }
}
