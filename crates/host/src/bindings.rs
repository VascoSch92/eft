//! Host bindings for the nine plugin worlds in `wit/agent.wit`.
//!
//! Each world gets its own module. The `grant` resource maps to [`Grant`],
//! so a tool's `borrow<grant>` is a handle to a host value the kernel minted.

/// Host side of the `grant` resource: minted by the kernel after the gate
/// allows one call.
pub struct Grant;

pub mod source {
    wasmtime::component::bindgen!({
        path: "../../wit",
        world: "harness:api/source",
        with: { "harness:api/types.grant": super::Grant },
    });
}

pub mod projection {
    wasmtime::component::bindgen!({
        path: "../../wit",
        world: "harness:api/projection",
        with: { "harness:api/types.grant": super::Grant },
    });
}

pub mod compactor {
    wasmtime::component::bindgen!({
        path: "../../wit",
        world: "harness:api/compactor",
        with: { "harness:api/types.grant": super::Grant },
    });
}

pub mod policy {
    wasmtime::component::bindgen!({
        path: "../../wit",
        world: "harness:api/policy",
        with: { "harness:api/types.grant": super::Grant },
    });
}

pub mod tool {
    wasmtime::component::bindgen!({
        path: "../../wit",
        world: "harness:api/tool",
        with: { "harness:api/types.grant": super::Grant },
    });
}

pub mod driver {
    wasmtime::component::bindgen!({
        path: "../../wit",
        world: "harness:api/driver",
        with: { "harness:api/types.grant": super::Grant },
    });
}

pub mod model_adapter {
    wasmtime::component::bindgen!({
        path: "../../wit",
        world: "harness:api/model-adapter",
    });
}

pub mod verifier {
    wasmtime::component::bindgen!({
        path: "../../wit",
        world: "harness:api/verifier",
        with: { "harness:api/types.grant": super::Grant },
    });
}

pub mod stop_voter {
    wasmtime::component::bindgen!({
        path: "../../wit",
        world: "harness:api/stop-voter",
        with: { "harness:api/types.grant": super::Grant },
    });
}

#[cfg(test)]
mod tests {
    use super::Grant;
    use super::tool::Tool;
    use wasmtime::Store;
    use wasmtime::component::Resource;

    /// Compiles only if a tool's `borrow<grant>` is a handle to the host `Grant`.
    #[allow(dead_code)]
    fn tool_borrows_host_grant(tool: &Tool, store: &mut Store<()>, g: Resource<Grant>) {
        let _ = tool.call_invoke(store, "{}", g);
    }
}
