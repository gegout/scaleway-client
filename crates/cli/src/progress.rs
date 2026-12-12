//! Terminal progress (CHAT-02). A spinner with elapsed time and the last
//! status on a TTY; periodic log lines otherwise. Progress goes to stderr
//! and has no effect on behaviour.

use indicatif::{ProgressBar, ProgressStyle};
use scwc_application::ports::{ProgressEvent, ProgressSink};
use std::io::IsTerminal;
use std::sync::Mutex;
use std::time::{Duration, Instant};

pub struct TerminalProgress {
    spinner: Option<ProgressBar>,
    quiet: bool,
    last_line: Mutex<Option<(String, Instant)>>,
}

impl TerminalProgress {
    pub fn new(quiet: bool, color: bool) -> Self {
        let tty = std::io::stderr().is_terminal();
        let spinner = (tty && !quiet).then(|| {
            let bar = ProgressBar::new_spinner();
            let template = if color {
                "{spinner:.cyan} [{elapsed_precise}] {msg}"
            } else {
                "{spinner} [{elapsed_precise}] {msg}"
            };
            if let Ok(style) = ProgressStyle::with_template(template) {
                bar.set_style(style);
            }
            bar
        });
        Self {
            spinner,
            quiet,
            last_line: Mutex::new(None),
        }
    }

    /// Stop the spinner so normal output can be printed.
    pub fn finish(&self) {
        if let Some(bar) = &self.spinner {
            bar.finish_and_clear();
        }
    }
}

impl ProgressSink for TerminalProgress {
    fn emit(&self, event: ProgressEvent) {
        if self.quiet {
            return;
        }
        let text = format!("{}: {}", event.phase, event.message);
        match &self.spinner {
            Some(bar) => {
                bar.enable_steady_tick(Duration::from_millis(120));
                bar.set_message(text);
            }
            None => {
                // Non-TTY: one line per change, repeated at most every 15 s.
                let Ok(mut last) = self.last_line.lock() else {
                    return;
                };
                let repeat = last
                    .as_ref()
                    .is_some_and(|(t, at)| *t == text && at.elapsed() < Duration::from_secs(15));
                if !repeat {
                    match event.elapsed_secs {
                        Some(s) => eprintln!("[{s}s] {text}"),
                        None => eprintln!("{text}"),
                    }
                    *last = Some((text, Instant::now()));
                }
            }
        }
    }
}
