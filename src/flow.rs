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

/// Each question's key, which its answer must carry: the runtime gives
/// them to NeoShell (and Neo Flow's editor) alone.
static KEYS: std::sync::Mutex<std::collections::BTreeMap<String, String>> = std::sync::Mutex::new(std::collections::BTreeMap::new());

/// A question's key, from what `flow.approvals` gave.
fn key_of(approvals: &Value, id: &str) -> Option<String> {
    approvals.as_array()?.iter().find(|q| q["id"] == id)?["key"].as_str().map(str::to_owned)
}

fn questions(proxy: &Proxy<Msg>) {
    if let Ok(Value::Array(qs)) = ask("approvals", json!([])) {
        if let Ok(mut keys) = KEYS.lock() {
            keys.clear();
            for q in &qs {
                if let (Some(id), Some(k)) = (q["id"].as_str(), q["key"].as_str()) {
                    keys.insert(id.to_owned(), k.to_owned());
                }
            }
        }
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
    let kept = KEYS.lock().ok().and_then(|k| k.get(id).cloned());
    let key = kept.or_else(|| ask("approvals", json!([])).ok().and_then(|a| key_of(&a, id))).unwrap_or_default();
    if let Err(e) = ask("answer", json!([id, answer, {}, by(), key])) {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_answer_takes_its_questions_key_from_the_runtime() {
        let approvals = json!([{ "id": "page/1/send/0", "key": "k1" }, { "id": "page/2/send/0", "key": "k2" }]);
        assert_eq!(key_of(&approvals, "page/2/send/0").as_deref(), Some("k2"));
        assert_eq!(key_of(&approvals, "page/9/send/0"), None);
        assert_eq!(key_of(&json!([{ "id": "x" }]), "x"), None, "given no key: not one of the people's apps");
    }
}
