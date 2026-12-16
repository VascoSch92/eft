//! Host bindings for the nine plugin worlds in `wit/agent.wit`.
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

pub mod source {
    wasmtime::component::bindgen!({
        path: "../../wit",
        world: "harness:api/source",
        with: { "harness:api/types": super::tool::harness::api::types },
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

pub mod compactor {
    wasmtime::component::bindgen!({
        path: "../../wit",
        world: "harness:api/compactor",
        with: {
            "harness:api/types": super::tool::harness::api::types,
            "harness:api/log-read": super::tool::harness::api::log_read,
            "harness:api/plugin-types": super::tool::harness::api::plugin_types,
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

pub mod driver {
    wasmtime::component::bindgen!({
        path: "../../wit",
        world: "harness:api/driver",
        with: {
            "harness:api/types": super::tool::harness::api::types,
            "harness:api/log-read": super::tool::harness::api::log_read,
            "harness:api/plugin-types": super::tool::harness::api::plugin_types,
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

pub mod verifier {
    wasmtime::component::bindgen!({
        path: "../../wit",
        world: "harness:api/verifier",
        with: {
            "harness:api/types": super::tool::harness::api::types,
            "harness:api/log-read": super::tool::harness::api::log_read,
            "harness:api/plugin-types": super::tool::harness::api::plugin_types,
        },
    });
}

pub mod stop_voter {
    wasmtime::component::bindgen!({
        path: "../../wit",
        world: "harness:api/stop-voter",
        with: {
            "harness:api/types": super::tool::harness::api::types,
            "harness:api/log-read": super::tool::harness::api::log_read,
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
