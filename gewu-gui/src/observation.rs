use crate::view::escape;
use gewu_protocol::Observation;
use serde_json::Value;
use std::fmt::Write;

pub fn follows(value: &Value) -> bool {
    value["status"] == "running"
}

pub fn button(query: &Observation, caption: &str) -> String {
    format!(
        "<button type=\"button\" class=\"tool-more\" data-observe=\"{}\">{}</button>",
        escape(&serde_json::to_string(query).expect("observation serialization")),
        escape(caption)
    )
}

pub fn render(query: &Observation, value: &Value) -> String {
    let title = "Bash job";
    let mut out = format!(
        "<section id=\"observation\" class=\"workspace-browser\" role=\"dialog\" aria-label=\"{title}\"><div class=\"workspace-browser-card observation-card\"><header><strong>{title}</strong><button type=\"button\" data-observation-close aria-label=\"Close\">×</button></header>"
    );
    match query {
        Observation::Bash {
            job_id,
            stderr,
            cursor,
            ..
        } => {
            let status = value["status"].as_str().unwrap_or("unavailable");
            let _ = write!(
                out,
                "<p role=\"status\">{} · {} ms",
                escape(status),
                value["elapsed_ms"]
            );
            if !value["exit_code"].is_null() {
                let _ = write!(out, " · exit {}", value["exit_code"]);
            }
            if !value["signal"].is_null() {
                let _ = write!(out, " · signal {}", value["signal"]);
            }
            out.push_str("</p>");
            if let Some(error) = value["error"].as_str() {
                let _ = write!(out, "<p>{}</p>", escape(error));
            }
            if status == "unavailable" {
                out.push_str("<p>No retained job on this host. The server may have restarted or the record was evicted; this is not a success result.</p>");
            }
            for (stderr, label) in [(false, "Stdout"), (true, "Stderr")] {
                out.push_str(&button(
                    &Observation::Bash {
                        job_id: job_id.clone(),
                        stderr,
                        cursor: 0,
                        stop: false,
                    },
                    label,
                ));
            }
            if status == "running" || value["cleanup_pending"] == true {
                out.push_str(&button(
                    &Observation::Bash {
                        job_id: job_id.clone(),
                        stderr: *stderr,
                        cursor: *cursor,
                        stop: true,
                    },
                    "Stop job",
                ));
            }
            if value["more"] == true {
                out.push_str(&button(
                    &Observation::Bash {
                        job_id: job_id.clone(),
                        stderr: *stderr,
                        cursor: value["next_cursor"].as_u64().unwrap_or(0) as usize,
                        stop: false,
                    },
                    "Next output page",
                ));
            }
            let _ = write!(
                out,
                "<pre>{}</pre>",
                escape(value["output"].as_str().unwrap_or(""))
            );
            if value["truncated"] == true {
                let _ = write!(
                    out,
                    "<p>Output truncated; {} bytes discarded.</p>",
                    value["dropped_bytes"]
                );
            }
            if value["cleanup_pending"] == true {
                out.push_str("<p>Cleanup is not confirmed. Capacity remains occupied; Stop job retries cleanup.</p>");
            }
        }
        _ => unreachable!("child views use the shared conversation renderer"),
    }
    out.push_str("</div></section>");
    out
}
