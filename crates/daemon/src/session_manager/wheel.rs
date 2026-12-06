//! How far a session's app has been wheeled back from its live tail.
//!
//! A full-screen TUI that takes the mouse (claude, codex 0.170+) owns its own
//! scroll: a wheel reaches it as a mouse report and it redraws its window from
//! its own transcript. That position lives in the app, so it outlasts any one
//! client. Leave a session scrolled back and the next client to open it, on any
//! device, lands in the middle of the history. Nothing in the terminal shows
//! that the app is scrolled (docs/mobile-ui.md, "Jump to latest output").
//!
//! The reports on their way in are the only place the offset can be seen, and
//! every one of them passes through the daemon whichever client sent it. So the
//! daemon keeps the net count of wheel-UPs the app is holding and hands it to
//! each client that attaches (see `api::ws`). That client returns the app to its
//! tail when the user opens the session, and after a reconnect it knows how far
//! its jump-to-end has to go.
//!
//! The count is approximate the same way the client's is: an app that follows
//! new output on its own leaves it too high. That is harmless, because the app
//! stops at its own bottom and any extra wheel-DOWNs do nothing.

/// The count after `data` reached the app: +1 per wheel-up report and -1 per
/// wheel-down, never below zero. Each report is applied in order, the way the
/// app applies them. Its bottom absorbs a wheel-down, so a later wheel-up is
/// counted in full rather than cancelled by it.
///
/// Reads the two encodings xterm.js sends: SGR (`?1006`, also `?1016` pixels),
/// `ESC [ < b ; x ; y M`, and the legacy X10 form, `ESC [ M` plus three bytes
/// that each carry a value plus 32. Wheel buttons are 64 (up) and 65 (down).
/// Modifier bits (4, 8, 16) are ignored. 66/67 (horizontal) and anything with
/// bit 128 (extra buttons) are not vertical scroll. Arrow keys are not counted.
/// An app on the alternate screen without mouse reporting (vim, less) gets the
/// wheel as arrow keys, and no client can tell where its end is either.
pub(super) fn apply(mut up: u32, data: &[u8]) -> u32 {
    let mut i = 0;
    while let Some(off) = data[i..].iter().position(|&b| b == 0x1b) {
        i += off;
        let rest = &data[i..];
        let (button, len) = if let Some(sgr) = rest.strip_prefix(b"\x1b[<") {
            match sgr_button(sgr) {
                Some((b, n)) => (Some(b), 3 + n),
                None => (None, 1),
            }
        } else if rest.starts_with(b"\x1b[M") && rest.len() >= 6 {
            (rest[3].checked_sub(32).map(u32::from), 6)
        } else {
            (None, 1)
        };
        match button.and_then(vertical_wheel) {
            Some(true) => up = up.saturating_add(1),
            Some(false) => up = up.saturating_sub(1),
            None => {}
        }
        i += len;
    }
    up
}

/// `Some(true)` for wheel-up, `Some(false)` for wheel-down.
fn vertical_wheel(button: u32) -> Option<bool> {
    if button & 64 == 0 || button & 128 != 0 {
        return None;
    }
    match button & 3 {
        0 => Some(true),
        1 => Some(false),
        _ => None,
    }
}

/// The button of an SGR report's body, `b ; x ; y M` (after the `ESC [ <`),
/// and the body's length. `None` unless it is a whole, well-formed press.
/// Wheel events are always presses (`M`); a release (`m`) only follows a click.
fn sgr_button(body: &[u8]) -> Option<(u32, usize)> {
    let end = body
        .iter()
        .position(|b| !(b.is_ascii_digit() || *b == b';'))?;
    if body[end] != b'M' {
        return None;
    }
    let mut fields = std::str::from_utf8(&body[..end]).ok()?.split(';');
    let button = fields.next()?.parse().ok()?;
    let well_formed = fields.count() == 2;
    well_formed.then_some((button, end + 1))
}

#[cfg(test)]
mod tests {
    use super::apply;

    const UP: &str = "\x1b[<64;40;12M";
    const DOWN: &str = "\x1b[<65;40;12M";

    fn count(start: u32, s: &str) -> u32 {
        apply(start, s.as_bytes())
    }

    #[test]
    fn sgr_wheel_reports_count_up_and_down() {
        assert_eq!(count(0, UP), 1);
        assert_eq!(count(0, &UP.repeat(9)), 9);
        assert_eq!(count(9, &DOWN.repeat(4)), 5);
    }

    #[test]
    fn the_count_never_goes_below_the_tail() {
        // The app stops at its bottom: wheeling down there does nothing, so a
        // later wheel-up is a full step back, not a cancellation.
        assert_eq!(count(0, &(DOWN.repeat(3) + UP)), 1);
        assert_eq!(count(2, &DOWN.repeat(5)), 0);
    }

    #[test]
    fn a_burst_is_applied_report_by_report() {
        assert_eq!(count(0, &format!("{UP}{UP}{DOWN}{DOWN}{DOWN}{UP}")), 1);
    }

    #[test]
    fn modifiers_do_not_hide_the_wheel() {
        // shift 4, meta 8, ctrl 16.
        assert_eq!(count(0, "\x1b[<68;1;1M\x1b[<72;1;1M\x1b[<80;1;1M"), 3);
        assert_eq!(count(3, "\x1b[<69;1;1M"), 2);
    }

    #[test]
    fn clicks_motion_and_horizontal_wheel_are_not_scroll() {
        let other = [
            "\x1b[<0;10;5M",   // left press
            "\x1b[<0;10;5m",   // left release
            "\x1b[<35;10;5M",  // buttonless motion
            "\x1b[<32;10;5M",  // drag
            "\x1b[<66;10;5M",  // wheel left
            "\x1b[<67;10;5M",  // wheel right
            "\x1b[<128;10;5M", // button 8
            "\x1b[<64;10M",    // malformed: two fields
            "\x1b[<64;10;5",   // cut short
            "\x1b[A\x1b[B",    // arrow keys (the alternate screen's wheel without mouse mode)
            "\x1b[1;5F",       // ctrl+end
            "plain text\r",
        ];
        for s in other {
            assert_eq!(count(2, s), 2, "{s:?}");
        }
    }

    #[test]
    fn x10_wheel_reports_count_too() {
        // ESC [ M, then button+32, col+32, row+32.
        let up = [0x1b, b'[', b'M', 96, 32 + 40, 32 + 12];
        let down = [0x1b, b'[', b'M', 97, 32 + 40, 32 + 12];
        let click = [0x1b, b'[', b'M', 32, 32 + 40, 32 + 12];
        let mut burst = up.repeat(3);
        burst.extend_from_slice(&down);
        burst.extend_from_slice(&click);
        assert_eq!(apply(0, &burst), 2);
        // Cut short: not a report.
        assert_eq!(apply(0, &up[..5]), 0);
    }

    #[test]
    fn reports_mixed_into_typed_input_are_found() {
        assert_eq!(count(0, &format!("ls{UP}\x1b[A{UP}x")), 2);
    }
}
