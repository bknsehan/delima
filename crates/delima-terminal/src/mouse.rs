//! Mouse handling: `SGR 1006` forwarding for mouse-aware applications and
//! click-to-move-cursor for plain shells.
//!
//! Everything here is pure: a pointer event becomes either an escape sequence
//! or a decision, and the widget only executes the result. That keeps the
//! delicate parts (button masks, drag-versus-click, column deltas) testable.

use alacritty_terminal::term::TermMode;

/// Pointer button as reported by GDK.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Button {
    /// Left button.
    Left,
    /// Middle button (paste).
    Middle,
    /// Right button.
    Right,
    /// Wheel up.
    WheelUp,
    /// Wheel down.
    WheelDown,
}

impl Button {
    /// xterm button code for a press.
    #[must_use]
    pub fn code(self) -> u32 {
        match self {
            Self::Left => 0,
            Self::Middle => 1,
            Self::Right => 2,
            Self::WheelUp => 64,
            Self::WheelDown => 65,
        }
    }

    /// Whether the button is a wheel notch rather than a physical button.
    #[must_use]
    pub fn is_wheel(self) -> bool {
        matches!(self, Self::WheelUp | Self::WheelDown)
    }
}

/// Modifier state carried into the mouse report.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Modifiers {
    /// Shift held.
    pub shift: bool,
    /// Alt held.
    pub alt: bool,
    /// Ctrl held.
    pub ctrl: bool,
}

impl Modifiers {
    /// Bit mask added to the button code in `SGR 1006`.
    #[must_use]
    pub fn bits(self) -> u32 {
        let mut bits = 0;
        if self.shift {
            bits |= 4;
        }
        if self.alt {
            bits |= 8;
        }
        if self.ctrl {
            bits |= 16;
        }
        bits
    }

    /// Whether any modifier is held.
    #[must_use]
    pub fn any(self) -> bool {
        self.shift || self.alt || self.ctrl
    }
}

/// One `SGR 1006` mouse report.
///
/// `column`/`line` are zero-based cell coordinates; the wire format is
/// one-based, which this converts.
#[must_use]
pub fn sgr_mouse(
    button: Button,
    column: usize,
    line: usize,
    pressed: bool,
    modifiers: Modifiers,
) -> String {
    let code = button.code() + modifiers.bits();
    // A release repeats the button code and switches the final byte to `m`.
    let final_byte = if pressed { 'M' } else { 'm' };
    format!("\x1b[<{};{};{}{}", code, column + 1, line + 1, final_byte)
}

/// Motion report for drag/motion tracking.
#[must_use]
pub fn sgr_motion(
    column: usize,
    line: usize,
    button: Option<Button>,
    modifiers: Modifiers,
) -> String {
    let code = 32 + button.map_or(3, Button::code) + modifiers.bits();
    format!("\x1b[<{};{};{}M", code, column + 1, line + 1)
}

/// Encodes a mouse report using the encoding the application negotiated.
///
/// `SGR 1006` is preferred (it can express release and arbitrary
/// coordinates); `UTF-8 1005` and the legacy X10 byte encoding are fallbacks.
/// Coordinates are zero-based cells and become one-based on the wire.
#[must_use]
pub fn mouse_report(
    mode: TermMode,
    button: Button,
    column: usize,
    line: usize,
    pressed: bool,
    modifiers: Modifiers,
) -> String {
    if mode.contains(TermMode::SGR_MOUSE) {
        return sgr_mouse(button, column, line, pressed, modifiers);
    }
    // The non-SGR protocols cannot distinguish a per-button release; they
    // always send button 3. Wheel events are presses with their wheel code.
    let release = !pressed && !button.is_wheel();
    let code = if release {
        3 + modifiers.bits()
    } else {
        button.code() + modifiers.bits()
    };
    encode_coordinates(mode, code, column, line)
}

/// Encodes a motion report using the negotiated mouse encoding.
#[must_use]
pub fn mouse_motion_report(
    mode: TermMode,
    column: usize,
    line: usize,
    button: Option<Button>,
    modifiers: Modifiers,
) -> String {
    if mode.contains(TermMode::SGR_MOUSE) {
        return sgr_motion(column, line, button, modifiers);
    }
    let code = 32 + button.map_or(3, Button::code) + modifiers.bits();
    encode_coordinates(mode, code, column, line)
}

fn encode_coordinates(mode: TermMode, code: u32, column: usize, line: usize) -> String {
    let values = [code + 32, coordinate(column) + 32, coordinate(line) + 32];
    let utf8 = mode.contains(TermMode::UTF8_MOUSE);
    let mut out = String::from("\x1b[M");
    for value in values {
        if utf8 {
            out.push(char::from_u32(value).unwrap_or('?'));
        } else {
            // The legacy protocol carries single bytes and cannot represent
            // coordinates past column/row 223; clamp rather than wrap.
            out.push(char::from(u8::try_from(value).unwrap_or(u8::MAX)));
        }
    }
    out
}

fn coordinate(index: usize) -> u32 {
    u32::try_from(index.saturating_add(1)).unwrap_or(u32::MAX)
}

/// Cursor-key fallback for wheel events in an alternate-screen application
/// that did not request mouse reporting but left `DECSET 1007` enabled.
///
/// Positive `notches` mean wheel-up. The arrow encoding follows DECCKM
/// (`APP_CURSOR`): `SS3 A/B` in application mode, `CSI A/B` otherwise.
#[must_use]
pub fn alternate_scroll_sequence(notches: i32, app_cursor: bool) -> String {
    let (key, count) = if notches > 0 {
        (if app_cursor { "\x1bOA" } else { "\x1b[A" }, notches)
    } else {
        (if app_cursor { "\x1bOB" } else { "\x1b[B" }, notches.saturating_abs())
    };
    key.repeat(usize::try_from(count).unwrap_or(0))
}

/// What a completed pointer gesture should do.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ClickAction {
    /// Forward the press/release to the application (mouse reporting is on).
    Forward,
    /// Move the shell's cursor by `delta` cells and let it redraw.
    MoveCursor {
        /// Negative moves left, positive moves right.
        delta: i32,
    },
    /// Move the shell's cursor across visual lines and columns.
    MoveCursorLines {
        /// Negative moves up, positive moves down.
        row_delta: i32,
        /// Negative moves left, positive moves right.
        column_delta: i32,
    },
    /// Extend or start a text selection.
    Select,
    /// Nothing to do.
    Ignore,
}

/// Inputs for the click decision.
#[derive(Clone, Copy, Debug)]
pub struct ClickContext {
    /// Cursor column.
    pub cursor_column: usize,
    /// Cursor line.
    pub cursor_line: i32,
    /// Clicked column.
    pub column: usize,
    /// Clicked line.
    pub line: i32,
    /// Columns in the grid, used to linearise soft-wrapped rows.
    pub columns: usize,
    /// Clicked row and cursor row are connected by `WRAPLINE`.
    pub wrapped: bool,
    /// Viewport row of the active `OSC 133` prompt start, when known.
    pub prompt_start_line: Option<i32>,
    /// A command is currently running (between `OSC 133` `C` and `D`).
    pub running: bool,
    /// Alt was held (an explicit "move the cursor here" gesture).
    pub alt: bool,
    /// The pointer moved between press and release.
    pub dragged: bool,
    /// The application asked for mouse reports.
    pub mouse_reporting: bool,
    /// The click landed on a URL and Ctrl is held.
    pub ctrl: bool,
}

/// Decides what a click means.
///
/// Precedence: an application that owns the mouse always gets the event; a
/// drag is a selection; `Ctrl+Click` on a URL opens it (handled by the caller);
/// a click on the cursor's own line moves horizontally; clicks between rows
/// connected purely by soft wrapping use linear Left/Right movement so the
/// shell never mistakes them for history navigation; any other cross-line
/// click moves the cursor only when it stays within the active prompt input
/// (`Alt+Click` is always allowed); anything else starts a selection.
#[must_use]
pub fn plan_click(context: ClickContext) -> ClickAction {
    if context.mouse_reporting {
        return ClickAction::Forward;
    }
    if context.dragged {
        return ClickAction::Select;
    }
    if context.ctrl {
        return ClickAction::Ignore;
    }
    let row_delta = i64::from(context.line) - i64::from(context.cursor_line);
    if row_delta == 0 {
        let delta = context.column as i64 - context.cursor_column as i64;
        if delta == 0 {
            return ClickAction::Ignore;
        }
        return ClickAction::MoveCursor {
            delta: i32::try_from(delta).unwrap_or(0),
        };
    }
    if context.wrapped {
        // Same logical line: a linear cell delta is exactly what wrapped shell
        // editing expects and never reaches for `Up`/`Down`.
        let columns = context.columns.max(1) as i64;
        let delta = row_delta * columns + context.column as i64 - context.cursor_column as i64;
        if delta == 0 {
            return ClickAction::Ignore;
        }
        return ClickAction::MoveCursor {
            delta: i32::try_from(delta).unwrap_or(if delta < 0 { i32::MIN } else { i32::MAX }),
        };
    }
    let in_prompt = !context.running
        && context
            .prompt_start_line
            .is_some_and(|start| context.line >= start);
    if !context.alt && !in_prompt {
        return ClickAction::Select;
    }
    let row_delta =
        i32::try_from(row_delta).unwrap_or(if row_delta < 0 { i32::MIN } else { i32::MAX });
    let column_delta = context.column as i64 - context.cursor_column as i64;
    let column_delta =
        i32::try_from(column_delta).unwrap_or(if column_delta < 0 { i32::MIN } else { i32::MAX });
    if row_delta == 0 && column_delta == 0 {
        return ClickAction::Ignore;
    }
    ClickAction::MoveCursorLines {
        row_delta,
        column_delta,
    }
}

/// Arrow-key sequence that walks the shell cursor `delta` cells horizontally.
#[must_use]
pub fn arrow_sequence(delta: i32) -> String {
    let (count, key) = if delta < 0 {
        (delta.unsigned_abs(), "\x1b[D")
    } else {
        (delta as u32, "\x1b[C")
    };
    key.repeat(count as usize)
}

/// Arrow-key sequence for a cross-line cursor move.
///
/// Vertical arrows come first, respecting DECCKM application cursor mode, then
/// horizontal arrows `column_delta` times.
#[must_use]
pub fn move_cursor_sequence(row_delta: i32, column_delta: i32, app_cursor: bool) -> String {
    let (up, down) = if app_cursor {
        ("\x1bOA", "\x1bOB")
    } else {
        ("\x1b[A", "\x1b[B")
    };
    let (key, count) = if row_delta < 0 {
        (up, row_delta.unsigned_abs())
    } else {
        (down, row_delta as u32)
    };
    let mut out = key.repeat(count as usize);
    out.push_str(&arrow_sequence(column_delta));
    out
}

/// Whether the terminal is in a mode that wants raw mouse reports.
#[must_use]
pub fn mouse_reporting(mode: TermMode) -> bool {
    mode.intersects(TermMode::MOUSE_REPORT_CLICK | TermMode::MOUSE_MOTION | TermMode::MOUSE_DRAG)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn context() -> ClickContext {
        ClickContext {
            cursor_column: 12,
            cursor_line: 4,
            column: 12,
            line: 4,
            columns: 80,
            wrapped: false,
            prompt_start_line: None,
            running: false,
            alt: false,
            dragged: false,
            mouse_reporting: false,
            ctrl: false,
        }
    }

    #[test]
    fn click_right_of_the_cursor_moves_right() {
        let action = plan_click(ClickContext {
            column: 20,
            ..context()
        });
        assert_eq!(action, ClickAction::MoveCursor { delta: 8 });
        assert_eq!(arrow_sequence(8), "\x1b[C".repeat(8));
    }

    #[test]
    fn click_left_of_the_cursor_moves_left() {
        let action = plan_click(ClickContext {
            column: 3,
            ..context()
        });
        assert_eq!(action, ClickAction::MoveCursor { delta: -9 });
        assert_eq!(arrow_sequence(-9), "\x1b[D".repeat(9));
    }

    #[test]
    fn click_on_the_cursor_itself_does_nothing() {
        assert_eq!(plan_click(context()), ClickAction::Ignore);
        assert!(arrow_sequence(0).is_empty());
    }

    #[test]
    fn dragging_selects_instead_of_moving_the_cursor() {
        let action = plan_click(ClickContext {
            column: 30,
            dragged: true,
            ..context()
        });
        assert_eq!(action, ClickAction::Select);
    }

    #[test]
    fn click_on_another_line_starts_a_selection() {
        let action = plan_click(ClickContext {
            line: 1,
            ..context()
        });
        assert_eq!(action, ClickAction::Select);
    }

    #[test]
    fn alt_click_moves_from_any_line() {
        let action = plan_click(ClickContext {
            line: 9,
            column: 14,
            alt: true,
            ..context()
        });
        assert_eq!(
            action,
            ClickAction::MoveCursorLines {
                row_delta: 5,
                column_delta: 2,
            }
        );
        assert_eq!(
            move_cursor_sequence(5, 2, false),
            format!("{}{}", "\x1b[B".repeat(5), "\x1b[C".repeat(2))
        );
        assert_eq!(
            move_cursor_sequence(-5, -2, true),
            format!("{}{}", "\x1bOA".repeat(5), "\x1b[D".repeat(2))
        );
    }

    #[test]
    fn soft_wrapped_click_uses_linear_horizontal_delta() {
        let action = plan_click(ClickContext {
            cursor_line: 4,
            cursor_column: 76,
            line: 5,
            column: 2,
            columns: 80,
            wrapped: true,
            ..context()
        });
        assert_eq!(action, ClickAction::MoveCursor { delta: 6 });
        let sequence = arrow_sequence(6);
        assert!(!sequence.contains("\x1b[A") && !sequence.contains("\x1b[B"));

        let up = plan_click(ClickContext {
            cursor_line: 5,
            cursor_column: 3,
            line: 4,
            column: 78,
            columns: 80,
            wrapped: true,
            ..context()
        });
        assert_eq!(up, ClickAction::MoveCursor { delta: -5 });
    }

    #[test]
    fn cross_line_click_allowed_only_inside_the_active_prompt_input() {
        let inside = plan_click(ClickContext {
            cursor_line: 6,
            cursor_column: 4,
            line: 7,
            column: 5,
            prompt_start_line: Some(5),
            running: false,
            ..context()
        });
        assert_eq!(
            inside,
            ClickAction::MoveCursorLines {
                row_delta: 1,
                column_delta: 1,
            }
        );

        let before_prompt = plan_click(ClickContext {
            cursor_line: 6,
            line: 4,
            prompt_start_line: Some(5),
            running: false,
            ..context()
        });
        assert_eq!(before_prompt, ClickAction::Select);

        let running = plan_click(ClickContext {
            cursor_line: 6,
            line: 7,
            prompt_start_line: Some(5),
            running: true,
            ..context()
        });
        assert_eq!(running, ClickAction::Select);

        let no_prompt_alt = plan_click(ClickContext {
            cursor_line: 6,
            line: 7,
            alt: true,
            prompt_start_line: None,
            ..context()
        });
        assert_eq!(
            no_prompt_alt,
            ClickAction::MoveCursorLines {
                row_delta: 1,
                column_delta: 0,
            }
        );
    }

    #[test]
    fn mouse_reporting_takes_precedence() {
        let action = plan_click(ClickContext {
            mouse_reporting: true,
            dragged: true,
            ..context()
        });
        assert_eq!(action, ClickAction::Forward);
    }

    #[test]
    fn ctrl_click_is_left_to_the_link_handler() {
        let action = plan_click(ClickContext {
            ctrl: true,
            ..context()
        });
        assert_eq!(action, ClickAction::Ignore);
    }

    #[test]
    fn sgr_reports_are_one_based() {
        assert_eq!(
            sgr_mouse(Button::Left, 0, 0, true, Modifiers::default()),
            "\x1b[<0;1;1M"
        );
        assert_eq!(
            sgr_mouse(Button::Left, 4, 2, false, Modifiers::default()),
            "\x1b[<0;5;3m"
        );
        assert_eq!(
            sgr_mouse(
                Button::WheelUp,
                1,
                1,
                true,
                Modifiers {
                    ctrl: true,
                    ..Modifiers::default()
                }
            ),
            "\x1b[<80;2;2M"
        );
    }

    #[test]
    fn sgr_motion_reports_drags() {
        assert_eq!(
            sgr_motion(2, 3, Some(Button::Left), Modifiers::default()),
            "\x1b[<32;3;4M"
        );
        assert_eq!(
            sgr_motion(0, 0, None, Modifiers::default()),
            "\x1b[<35;1;1M"
        );
    }

    #[test]
    fn detects_mouse_reporting_modes() {
        assert!(mouse_reporting(TermMode::MOUSE_REPORT_CLICK));
        assert!(mouse_reporting(TermMode::MOUSE_DRAG));
        assert!(!mouse_reporting(TermMode::SHOW_CURSOR));
    }

    #[test]
    fn mouse_reports_follow_the_negotiated_encoding() {
        let sgr = TermMode::SGR_MOUSE;
        assert_eq!(
            mouse_report(
                sgr,
                Button::WheelUp,
                9,
                4,
                true,
                Modifiers::default()
            ),
            "\x1b[<64;10;5M"
        );

        // Legacy X10: ESC[M + (Cb, Cx, Cy) as bytes biased by 32.
        let legacy = mouse_report(
            TermMode::empty(),
            Button::WheelUp,
            9,
            4,
            true,
            Modifiers::default(),
        );
        assert_eq!(legacy.as_bytes(), b"\x1b[M`*%");

        // UTF-8 1005 extends the biased coordinates beyond one byte.
        let utf8 = mouse_report(
            TermMode::UTF8_MOUSE,
            Button::Left,
            300,
            4,
            true,
            Modifiers::default(),
        );
        let mut expected = String::from("\x1b[M");
        expected.push(char::from_u32(0 + 32).unwrap());
        expected.push(char::from_u32(301 + 32).unwrap());
        expected.push(char::from_u32(5 + 32).unwrap());
        assert_eq!(utf8, expected);
        assert!(utf8.as_bytes().len() > 6, "wide UTF-8 coordinate was truncated");

        // Non-SGR release repeats button 3 instead of the released button and
        // still carries modifiers.
        let release = mouse_report(
            TermMode::empty(),
            Button::Left,
            0,
            0,
            false,
            Modifiers {
                ctrl: true,
                ..Modifiers::default()
            },
        );
        assert_eq!(release.as_bytes()[3], 3 + 16 + 32);
    }

    #[test]
    fn wheel_report_carries_pointer_cell_and_modifiers() {
        let mode = TermMode::MOUSE_REPORT_CLICK | TermMode::SGR_MOUSE;
        assert_eq!(
            mouse_report(
                mode,
                Button::WheelDown,
                42,
                7,
                true,
                Modifiers {
                    shift: true,
                    ctrl: true,
                    ..Modifiers::default()
                }
            ),
            "\x1b[<85;43;8M"
        );
    }

    #[test]
    fn alternate_scroll_uses_cursor_arrows_respecting_decckm() {
        assert_eq!(alternate_scroll_sequence(2, false), "\x1b[A\x1b[A");
        assert_eq!(alternate_scroll_sequence(-1, false), "\x1b[B");
        assert_eq!(alternate_scroll_sequence(1, true), "\x1bOA");
        assert_eq!(alternate_scroll_sequence(-2, true), "\x1bOB\x1bOB");
        assert!(alternate_scroll_sequence(0, true).is_empty());
    }
}
