//! Shared formatting for dwm's human-facing stderr output.

use owo_colors::OwoColorize;
use std::fmt;

/// Print a warning to stderr: something went wrong, but dwm carries on.
///
/// ```ignore
/// warn!("could not list Rex panes: {e:#}");
/// ```
macro_rules! warn {
    ($($arg:tt)*) => {
        eprintln!("{}", $crate::ui::warning_line(format_args!($($arg)*)))
    };
}

/// The line [`warn!`] prints, without its newline.
pub fn warning_line(message: fmt::Arguments) -> String {
    format!("{} {message}", "warning:".yellow())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn warning_line_prefixes_a_yellow_label() {
        let n = 3;
        assert_eq!(
            warning_line(format_args!("{n} things went wrong")),
            format!("{} 3 things went wrong", "warning:".yellow())
        );
    }
}
