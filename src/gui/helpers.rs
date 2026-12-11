use std::borrow::Cow;

use native_windows_gui as nwg;

/// Shows a command's error: a cancelled UAC prompt as a plain message (nothing was changed), anything else as an error.
pub fn show_command_error<P: Into<nwg::ControlHandle>>(parent: P, title: &str, err: &str) {
    if crate::usbipd::is_cancelled(err) {
        nwg::modal_info_message(parent, "WSL USB Manager", err);
    } else {
        nwg::modal_error_message(parent, title, err);
    }
}

/// Shortens `s` to at most `max_len` characters by replacing its middle with "...". Counts characters, not bytes, so a
/// non-ASCII device name or status line never splits inside a character.
pub fn ellipsize_middle(s: &'_ str, max_len: usize) -> Cow<'_, str> {
    let count = s.chars().count();
    if count <= max_len {
        Cow::Borrowed(s)
    } else {
        let part_len = max_len.saturating_sub(3) / 2;
        let start_part: String = s.chars().take(part_len).collect();
        let end_part: String = s.chars().skip(count - part_len).collect();

        Cow::Owned(format!(
            "{}...{}",
            start_part.trim_end(),
            end_part.trim_start()
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::ellipsize_middle;

    #[test]
    fn ellipsize_counts_characters() {
        assert_eq!(ellipsize_middle("short", 30), "short");
        assert_eq!(ellipsize_middle("abcdefghijkl", 9), "abc...jkl");
        let s = "Ünïcödé dévîcé – ä vërÿ löng nämé wïth àccénts";
        let out = ellipsize_middle(s, 20);
        assert!(out.chars().count() <= 20, "{out}");
        assert!(out.contains("..."));
    }
}
