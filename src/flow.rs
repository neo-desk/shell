//! Neo Flow's runtime, as NeoShell hears it: its questions, shown as
//! cards with their answers, and its runs, for a stop switch. Everything
//! goes over the runtime's socket (prefix `flow`); nothing here decides
//! anything for the person.

use std::time::Duration;

use neo::Proxy;
use neo_desktop::control::ipc;
use serde_json::{Value, json};

use crate::{FlowQuestion, FlowRun, Msg};

fn ask(query: &str, args: Value) -> Result<Value, String> {
    ipc::ask("flow", &json!({ "run": format!("flow.{query}"), "args": args }))
}

/// Who answered, for the run log.
fn by() -> String {
    let user = std::env::var("USER").or_else(|_| std::env::var("USERNAME")).unwrap_or_else(|_| "someone".into());
    format!("{user} via NeoShell")
}

fn questions(proxy: &Proxy<Msg>) {
    if let Ok(Value::Array(qs)) = ask("approvals", json!([])) {
        for q in qs.iter().filter_map(FlowQuestion::of) {
            proxy.send(Msg::FlowAsked(q));
        }
    }
}

fn runs(proxy: &Proxy<Msg>) {
    if let Ok(Value::Array(rs)) = ask("runs", json!([])) {
        proxy.send(Msg::FlowRuns(rs.iter().filter_map(FlowRun::of).collect()));
    }
}

/// Follows the runtime for as long as NeoShell runs, coming back to it
/// whenever it starts again.
pub fn follow(proxy: Proxy<Msg>) {
    loop {
        if ipc::ask("flow", &json!({ "hello": true })).is_ok() {
            questions(&proxy);
            runs(&proxy);
            let p = proxy.clone();
            let _ = ipc::watch("flow", &[], |e| {
                let fields = &e["fields"];
                match e["event"].as_str().unwrap_or_default() {
                    "flow.approval-asked" => questions(&p),
                    "flow.approval-ended" => {
                        if let Some(id) = fields["id"].as_str() {
                            p.send(Msg::FlowAnswered(id.to_owned()));
                        }
                        runs(&p);
                    }
                    "flow.run-started" | "flow.run-ended" | "flow.run-resumed" => runs(&p),
                    _ => {}
                }
                true
            });
            // The runtime has gone: nothing of it is running now.
            proxy.send(Msg::FlowRuns(vec![]));
        }
        std::thread::sleep(Duration::from_secs(2));
    }
}

/// Answers a question, as the person did on its card.
pub fn answer(id: &str, answer: &str) {
    if let Err(e) = ask("answer", json!([id, answer, {}, by()])) {
        eprintln!("neo-shell: could not answer Neo Flow: {e}");
    }
}

/// Stops one flow's runs, or every run.
pub fn stop(flow: Option<&str>) {
    let done = match flow {
        Some(f) => ask("stop", json!([f])),
        None => ask("stop-all", json!([])),
    };
    if let Err(e) = done {
        eprintln!("neo-shell: could not stop Neo Flow's runs: {e}");
    }
}
