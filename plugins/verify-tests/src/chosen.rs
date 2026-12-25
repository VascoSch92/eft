//! The tests that you chose. This is all that you change in your copy of the
//! crate. The files are below `src/` too, as this for a task whose prompt is
//! `total() is wrong. Fix it.`:
//!
//! ```ignore
//! pub const CASES: &[Case] = &[Case {
//!     prompt: "total() is wrong. Fix it.",
//!     needs: &["python-3.13"],
//!     tests: &[
//!         Test { name: "some", argv: &["python3", "tests/total.py", "1", "2"], prints: "3\n" },
//!         Test { name: "none", argv: &["python3", "tests/total.py"], prints: "0\n" },
//!     ],
//!     files: &[("tests/total.py", include_bytes!("total/total.py"))],
//!     reference: include_bytes!("total/reference.patch"),
//!     wrong: &[include_bytes!("total/wrong.patch")],
//! }];
//! ```

#[allow(unused_imports)]
use crate::{Case, Test};

pub const CASES: &[Case] = &[];
