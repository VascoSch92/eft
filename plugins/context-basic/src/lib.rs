//! Default context: the system prompt, then the most recent events that
//! fit in the token budget, oldest first, one per line. A token counts as
//! four bytes.
//!
//! Event bodies hold payloads by reference (F1), and `log-read` can't fetch
//! a blob, so each line shows an event's seq, kind and body.

wit_bindgen::generate!({ path: "../../wit", world: "harness:api/projection" });

use harness::api::log_read;

const SYSTEM: &str = "You are eft, a coding agent working in the user's workspace. \
Use the tools to read and change files and to run commands. \
Each call says what it will touch, and some calls wait for the user's approval.";

/// Events read at a time, going back from the newest.
const PAGE: u64 = 64;

struct ContextBasic;

impl Guest for ContextBasic {
    fn view(at: Seqno, budget_tokens: u32) -> String {
        // `usize` is 32 bits on wasm32.
        let budget = (budget_tokens as usize).saturating_mul(4);
        if SYSTEM.len() >= budget {
            return SYSTEM[..budget].to_string();
        }
        let mut left = budget - SYSTEM.len();
        let mut lines = Vec::new();
        let mut end = log_read::head().min(at);
        'pages: while end > 0 {
            let start = end.saturating_sub(PAGE - 1).max(1);
            for e in log_read::read(start, (end - start + 1) as u32).iter().rev() {
                let line = format!("\n{} {} {}", e.seq, e.kind, e.body);
                if line.len() > left {
                    break 'pages;
                }
                left -= line.len();
                lines.push(line);
            }
            end = start - 1;
        }
        let mut out = SYSTEM.to_string();
        out.extend(lines.into_iter().rev());
        out
    }
}

export!(ContextBasic);
