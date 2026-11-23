use super::prelude::*;
use std::io::Write;

/// Temporary debugging builtin: dump fish's internal process/event bookkeeping to stderr.
/// Not part of fish; added only for the xargs `--on-process-exit` investigation.
pub fn diag(parser: &mut Parser, _streams: &mut IoStreams, _argv: &mut [&wstr]) -> BuiltinResult {
    let mut lines: Vec<String> = Vec::new();
    lines.push(format!("DIAG jobs={}", parser.jobs().len()));
    for j in parser.jobs() {
        lines.push(format!(
            "DIAG JOB fg={} from_ev={} constructed={} completed={} nprocs={}",
            j.is_foreground(),
            j.from_event_handler(),
            j.is_constructed(),
            j.is_completed(),
            j.processes().len()
        ));
        for p in j.processes() {
            lines.push(format!(
                "DIAG  PROC pid={} completed={} status={} posted_proc_exit={} stopped={} gens={:?} internal={}",
                p.pid().map(|p| p.to_string()).unwrap_or_default(),
                p.is_completed(),
                p.status().status_value(),
                p.posted_proc_exit.load(),
                p.stopped.load(),
                p.gens.get(),
                p.is_internal()
            ));
        }
    }
    for wh in parser.wait_handles().iter() {
        lines.push(format!(
            "DIAG WAITHANDLE pid={} base={:?} status={:?}",
            wh.pid.to_string(),
            wh.base_name,
            wh.status()
        ));
    }
    for line in crate::event::diag_handlers() {
        lines.push(format!("DIAG {}", line));
    }
    for line in crate::event::diag_blocked_events() {
        lines.push(format!("DIAG {}", line));
    }
    for name in crate::function::get_names(false, parser.vars()) {
        let text = format!("{:?}", name);
        if text.contains("__xargs__job_exit_handler_") {
            lines.push(format!("DIAG FUNCTION_PRESENT name={}", text));
        }
    }
    for line in crate::event::diag_ring() {
        lines.push(format!("RING {}", line));
    }
    let mut err = std::io::stderr().lock();
    for line in lines {
        let _ = writeln!(err, "{}", line);
    }
    Ok(SUCCESS)
}
