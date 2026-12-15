//! Hello-world plugin: exports `greet` from the `eft:hello/hello` world.

wit_bindgen::generate!({
    world: "hello",
    path: "wit",
});

struct Hello;

impl Guest for Hello {
    fn greet(name: String) -> String {
        format!("hello, {name}")
    }
}

export!(Hello);
