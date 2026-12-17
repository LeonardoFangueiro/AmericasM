//! F8 `nui_list` and `nui_stats`: what the resource pages are doing, as console lines.

use americasm_nui::{BrowserProcessStats, NuiManager, ShellStats};

fn mib(bytes: u64) -> String {
    format!("{:.1} MiB", bytes as f64 / (1024.0 * 1024.0))
}

/// One line per resource page (sorted by layer), then a summary line.
pub fn list_lines(nui: &NuiManager) -> Vec<String> {
    let frames = nui.frame_infos();
    if frames.is_empty() {
        return vec!["nui_list: no resource pages".to_owned()];
    }
    let mut out = Vec::with_capacity(frames.len() + 2);
    out.push(format!(
        "{:<28} {:<10} {:<7} {:>7} {:>6} {:>6} flags",
        "resource", "state", "layer", "load ms", "msgs", "cbs"
    ));
    for f in &frames {
        let mut flags = Vec::new();
        if f.focus_owner {
            flags.push("focus");
        } else if f.has_focus_lease {
            flags.push("focus-below");
        }
        if f.options.lazy {
            flags.push("lazy");
        }
        if !f.options.callback_strict_mode {
            flags.push("strict-off");
        }
        if f.hidden {
            flags.push("hidden");
        }
        if f.callbacks_refused > 0 {
            flags.push("refused-calls");
        }
        out.push(format!(
            "{:<28} {:<10} {:<7} {:>7} {:>6} {:>6} {}",
            f.resource,
            f.stage.as_str(),
            f.layer.as_str(),
            f.last_load_ms.map_or_else(|| "-".to_owned(), |ms| ms.to_string()),
            f.messages_sent,
            f.callbacks_received,
            flags.join(",")
        ));
    }
    let s = nui.stats();
    out.push(format!(
        "{} pages: {} loaded, {} loading, {} waiting, {} lazy not used yet",
        s.registered, s.loaded, s.loading, s.waiting, s.lazy_unused
    ));
    out
}

/// Page counters, the host shell's queues and the browser's processes.
pub fn stats_lines(
    nui: &NuiManager,
    shell: Option<ShellStats>,
    browser: Option<BrowserProcessStats>,
) -> Vec<String> {
    let s = nui.stats();
    let mut out = vec![
        format!(
            "pages: {} registered, {} created, {} loaded, {} loading, {} waiting, {} lazy unused, {} hidden",
            s.registered, s.created, s.loaded, s.loading, s.waiting, s.lazy_unused, s.hidden
        ),
        format!(
            "load time: avg {} ms, slowest {} ms; page process crashes: {}",
            s.avg_load_ms.map_or_else(|| "-".to_owned(), |v| v.to_string()),
            s.max_load_ms.map_or_else(|| "-".to_owned(), |v| v.to_string()),
            s.crashes
        ),
        format!(
            "messages: {} to pages, {} broadcasts; callbacks: {} received, {} refused",
            s.messages_sent, s.broadcasts_sent, s.callbacks_received, s.callbacks_refused
        ),
        format!(
            "focus: {} lease(s), owner {}; DUIs: {}",
            s.focus_leases,
            s.focus_owner.as_deref().unwrap_or("-"),
            s.duis
        ),
    ];
    match shell {
        Some(sh) => out.push(format!(
            "browser shell: {} frames, {} loading, {} waiting to load, {} messages held, {} dropped, {} replies pending (generation {})",
            sh.frames,
            sh.loading,
            sh.waiting,
            sh.queued_messages,
            sh.dropped_messages,
            sh.pending_replies,
            sh.generation
        )),
        None => out.push("browser shell: no report yet (run nui_stats again)".to_owned()),
    }
    match browser {
        Some(b) => out.push(format!(
            "browser processes: {}, working set {}, private {}, CPU {} ms",
            b.processes,
            mib(b.working_set),
            mib(b.private_bytes),
            b.cpu_ms
        )),
        None => out.push(format!(
            "browser processes: not running ({})",
            nui.last_attach_detail()
        )),
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use americasm_nui::{NuiFrameOptions, NuiLayer};

    #[test]
    fn list_and_stats_describe_every_page() {
        let mut nui = NuiManager::new_headless();
        assert_eq!(list_lines(&nui), vec!["nui_list: no resource pages".to_owned()]);
        for i in 0..20 {
            let name = format!("res-{i}");
            if i == 3 {
                nui.set_frame_options(
                    &name,
                    NuiFrameOptions {
                        lazy: true,
                        callback_strict_mode: false,
                    },
                );
            }
            nui.mount_frame(
                &name,
                &format!("https://americasm-nui.local/{name}/index.html"),
                NuiLayer::Modal,
            )
            .unwrap();
        }
        nui.set_nui_focus_for("res-5", true, true);
        let lines = list_lines(&nui);
        assert_eq!(lines.len(), 22);
        assert!(lines.iter().any(|l| l.starts_with("res-3 ") && l.contains("lazy,strict-off")));
        assert!(lines.iter().any(|l| l.starts_with("res-5 ") && l.ends_with("focus")));
        assert!(lines.last().unwrap().contains("20 pages"));
        assert!(lines.last().unwrap().contains("1 lazy not used yet"));

        let stats = stats_lines(&nui, None, None);
        assert!(stats[0].contains("20 registered, 19 created"));
        assert!(stats[3].contains("owner res-5"));
        assert!(stats.iter().any(|l| l.contains("no report yet")));
        let shell = ShellStats {
            frames: 19,
            ..ShellStats::default()
        };
        let browser = BrowserProcessStats {
            processes: 5,
            working_set: 300 * 1024 * 1024,
            private_bytes: 200 * 1024 * 1024,
            cpu_ms: 1234,
        };
        let stats = stats_lines(&nui, Some(shell), Some(browser));
        assert!(stats.iter().any(|l| l.contains("19 frames")));
        assert!(stats.iter().any(|l| l.contains("processes: 5, working set 300.0 MiB")));
    }
}
